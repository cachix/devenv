mod cachix;
mod container;
mod dotenv;
mod gc;
mod machines;
mod search;

pub use gc::collect_garbage;

use self::dotenv::{DotenvConfig, DotenvEnvironment};
use super::{processes, tasks, util};
use crate::terminal::IsForegroundTerminal as _;
use devenv_activity::{
    Activity, ActivityInstrument, ActivityLevel, activity, instrument_activity, message,
};
use devenv_cache_core::compute_string_hash;
use devenv_core::{
    Backend, BuildOptions, Evaluator, VerbosityLevel,
    bootstrap_args::BootstrapArgs,
    cachix::{CACHIX_AUTH_TOKEN_ENV, CachixManager, CachixPaths},
    config::{CachixAuthToken, Input, NixBackendType, NixpkgsConfig},
    nix_args::{CliOptionsConfig, NixArgs, SecretspecData, parse_cli_options},
    nix_config::NixConfig,
    paths::{DEFAULT_LOCK_FILE, DevenvPaths},
    ports::PortAllocator,
    settings::{CacheSettings, InputOverrides, NixSettings, SecretSettings, ShellSettings},
};
use devenv_mailbox::{FrontendCommand, FrontendEvent};
use devenv_shell::dialect::{BashDialect, RcfileContext, ShellDialect, create_dialect};
use miette::{IntoDiagnostic, Result, WrapErr, bail, miette};
use once_cell::sync::{Lazy, OnceCell as SyncOnceCell};
use processes::ProcessManagerControl as _;
use serde::Serialize;
use sqlx::SqlitePool;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::future::Future;
use std::io::Write as _;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Output, Stdio};
use std::sync::Arc;
use tasks::Tasks;
use tokio::fs;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::process;
use tokio::sync::OnceCell;
use tracing::{Instrument, debug, debug_span, info, instrument, trace, warn};

/// Trailing guidance shown when the running manager doesn't recognise a process
/// name because it was started under a different configuration.
const RESTART_FOR_CONFIG_GUIDANCE: &str =
    "Restart it with `devenv processes down` and `devenv up -d` to pick up configuration changes";
enum AttachedCommandCompletion {
    Process {
        command: processes::ProcessCommand,
        response: Result<processes::ApiResponse>,
    },
    StopManager(Result<()>),
}

type AttachedCommandFuture<'a> = Pin<Box<dyn Future<Output = AttachedCommandCompletion> + 'a>>;

fn same_process_command(
    left: &processes::ProcessCommand,
    right: &processes::ProcessCommand,
) -> bool {
    matches!(
        (left, right),
        (
            processes::ProcessCommand::Restart(left),
            processes::ProcessCommand::Restart(right)
        ) | (
            processes::ProcessCommand::Stop(left),
            processes::ProcessCommand::Stop(right)
        ) if left == right
    )
}

fn capability_requests(
    task_configs: &[tasks::TaskConfig],
) -> Vec<processes::capabilities::CapabilityRequest> {
    task_configs
        .iter()
        .filter_map(|task| {
            let process = task.process.as_ref()?;
            if process.linux.capabilities.is_empty() {
                return None;
            }
            Some(processes::capabilities::CapabilityRequest::new(
                // The broker keys its allow list on this name and the manager
                // launches by the same helper's output; they must not drift.
                tasks::process_name(&task.name),
                process.linux.capabilities.clone(),
            ))
        })
        .collect()
}

/// Whether this invocation starts a process that needs Linux capabilities.
/// Disabled processes are declared to the broker for later starts but do not
/// make authentication mandatory when sudo cannot prompt.
fn capabilities_required_now(task_configs: &[tasks::TaskConfig]) -> bool {
    task_configs.iter().any(|task| {
        task.process
            .as_ref()
            .is_some_and(|process| process.start.enable && !process.linux.capabilities.is_empty())
    })
}

/// Detect whether we are running inside an AI coding agent.
///
/// LLM tools typically allocate a PTY so `is_terminal()` returns true, but their
/// verbose TUI output wastes tokens and a streaming attach view would hang them.
/// We use the `detect-coding-agent` crate to recognize well-known AI agents
/// (Claude Code, Cursor, Aider, ...) from their environment variables.
///
/// Only `AgentKind::Agent` counts. The crate's own `is_agent()` also matches
/// `AgentKind::Hybrid`, which marks environments that *can* run an agent rather
/// than ones that currently are, so it strips the TUI from humans at an
/// interactive prompt.
///
/// Set `DEVENV_NO_AI_AGENT=1` to opt out of detection (forces normal output/TUI
/// even when running under a detected agent). The result is cached for the
/// process lifetime.
pub fn is_ai_agent() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        if std::env::var_os("DEVENV_NO_AI_AGENT").is_some() {
            return false;
        }
        is_unattended_agent(detect_coding_agent::detect().map(|agent| agent.kind))
    })
}

/// Whether a detected coding environment runs without a human in the loop.
fn is_unattended_agent(kind: Option<detect_coding_agent::AgentKind>) -> bool {
    matches!(kind, Some(detect_coding_agent::AgentKind::Agent))
}

pub static DIRENVRC: Lazy<String> = Lazy::new(|| {
    include_str!("../../direnvrc").replace(
        "DEVENV_DIRENVRC_ROLLING_UPGRADE=0",
        "DEVENV_DIRENVRC_ROLLING_UPGRADE=1",
    )
});
pub static DIRENVRC_VERSION: Lazy<u8> = Lazy::new(|| {
    DIRENVRC
        .lines()
        .find(|line| line.contains("export DEVENV_DIRENVRC_VERSION"))
        .and_then(|line| line.split('=').next_back())
        .map(|version| version.trim())
        .and_then(|version| version.parse().ok())
        .unwrap_or(0)
});

#[derive(Clone, Debug)]
pub struct DevenvOptions {
    pub inputs: BTreeMap<String, Input>,
    pub imports: Vec<String>,
    pub git_root: Option<PathBuf>,
    pub nixpkgs_config: NixpkgsConfig,
    pub nix_settings: NixSettings,
    pub shell_settings: ShellSettings,
    pub cache_settings: CacheSettings,
    pub secret_settings: SecretSettings,
    pub input_overrides: InputOverrides,
    pub from_external: bool,
    pub require_version_match: bool,
    pub devenv_root: Option<PathBuf>,
    pub devenv_dotfile: Option<PathBuf>,
    pub devenv_state: Option<PathBuf>,
    /// Directory to run the interactive shell and `-- cmd` in. Set when the
    /// project root was discovered in a parent directory, so commands run from
    /// where the user invoked devenv rather than the (chdir'd) root. `None`
    /// inherits the process working directory.
    pub shell_cwd: Option<PathBuf>,
    pub is_testing: bool,
    /// Whether resolved SecretSpec values are made available to Nix module
    /// evaluation. Machine installs disable this so bootstrap credentials stay
    /// on the CLI side of the Nix/Rust boundary.
    pub expose_secretspec_values_to_nix: bool,
    /// Prepare output filtering only for shells supervised through a PTY.
    pub redact_shell_output: bool,
    /// Process whose exit revokes anonymous `as_path` files. `None` discovers
    /// the consuming shell automatically for environment exports.
    pub secretspec_file_owner: Option<u32>,
    /// Whether to require a `devenv.nix` file when there is no external source
    /// or module option override.
    pub require_project_file: bool,
}

impl DevenvOptions {
    /// Resolve the canonical devenv dotfile path from options.
    ///
    /// Applies canonicalization (to resolve symlinks) and profile suffix
    /// for state isolation. This must match the path used by `Devenv::new()`
    /// so that socket paths are consistent.
    pub fn resolve_dotfile(&self) -> Option<PathBuf> {
        let devenv_root = self
            .devenv_root
            .as_ref()
            .cloned()
            .or_else(|| std::env::current_dir().ok());
        let devenv_root = devenv_root.map(|r| std::fs::canonicalize(&r).unwrap_or(r))?;

        let base_dotfile = self
            .devenv_dotfile
            .as_ref()
            .map(|p| {
                p.parent()
                    .and_then(|parent| std::fs::canonicalize(parent).ok())
                    .map(|parent| parent.join(p.file_name().expect("dotfile must have a filename")))
                    .unwrap_or_else(|| p.clone())
            })
            .unwrap_or_else(|| devenv_root.join(".devenv"));

        Some(
            if let Some(suffix) = compute_profile_dir_suffix(&self.shell_settings.profiles) {
                base_dotfile.join(suffix)
            } else {
                base_dotfile
            },
        )
    }
}

impl Default for DevenvOptions {
    fn default() -> Self {
        Self {
            inputs: BTreeMap::new(),
            imports: Vec::new(),
            git_root: None,
            nixpkgs_config: NixpkgsConfig::default(),
            nix_settings: NixSettings::default(),
            shell_settings: ShellSettings::default(),
            cache_settings: CacheSettings::default(),
            secret_settings: SecretSettings::default(),
            input_overrides: InputOverrides::default(),
            from_external: false,
            require_version_match: false,
            devenv_root: None,
            devenv_dotfile: None,
            devenv_state: None,
            shell_cwd: None,
            is_testing: false,
            expose_secretspec_values_to_nix: true,
            redact_shell_output: false,
            secretspec_file_owner: Some(std::process::id()),
            require_project_file: true,
        }
    }
}

#[derive(Default, Debug)]
pub struct ProcessOptions {
    /// Whether the client follows the manager or returns after startup.
    pub mode: ClientRunMode,
    /// Whether the process should be logged to a file.
    pub log_to_file: bool,
    /// When true, fail if a port is in use instead of auto-allocating the next available.
    pub strict_ports: bool,
    /// Events from the terminal frontend. Only process events are consumed.
    pub frontend_event_rx: Option<tokio::sync::mpsc::Receiver<FrontendEvent>>,
    /// Commands for the terminal frontend while attached to an existing manager.
    pub frontend_command_tx: Option<tokio::sync::mpsc::Sender<FrontendCommand>>,
    /// When true with detach, spawn a daemon process instead of keeping
    /// processes in-process. Used by `devenv up -d`.
    pub daemon: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClientRunMode {
    #[default]
    Follow,
    ReturnAfterStart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClientInteractivity {
    Interactive,
    NonInteractive,
}

fn should_attach_to_running_manager(
    mode: ClientRunMode,
    interactivity: ClientInteractivity,
) -> bool {
    mode == ClientRunMode::Follow && interactivity == ClientInteractivity::Interactive
}

#[derive(Clone, Copy)]
enum ProcessStartOwnership {
    Unclaimed,
    Existing,
    Foreground,
    Detached,
}

fn should_clear_proxy_routes(ownership: ProcessStartOwnership, start_failed: bool) -> bool {
    match ownership {
        ProcessStartOwnership::Foreground => true,
        ProcessStartOwnership::Detached => start_failed,
        ProcessStartOwnership::Unclaimed | ProcessStartOwnership::Existing => false,
    }
}

/// Keep the startup lock and proxy routes while a slow daemon is still alive.
/// The PID file is published after the initial process graph is registered.
/// A slow or stuck daemon must not cause premature proxy route cleanup.
async fn wait_for_daemon_pid(
    child: &mut std::process::Child,
    pid_file: &Path,
    log_file_path: &Path,
    warning_after: std::time::Duration,
) -> Result<()> {
    let start = std::time::Instant::now();
    let mut warned = false;
    loop {
        if matches!(
            processes::check_pid_file(pid_file).await,
            Ok(processes::PidStatus::Running(_))
        ) {
            return Ok(());
        }
        if let Some(status) = child
            .try_wait()
            .into_diagnostic()
            .wrap_err("Failed to check daemon startup status")?
        {
            let log_contents = std::fs::read_to_string(log_file_path).unwrap_or_default();
            bail!("Daemon exited unexpectedly ({status}). Logs:\n{log_contents}");
        }
        if !warned && start.elapsed() >= warning_after {
            warn!(
                pid = child.id(),
                "Daemon is still starting; waiting for its manager PID file"
            );
            warned = true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// A shell command ready to be executed.
#[derive(Debug)]
pub struct ShellCommand {
    /// The shell command to execute
    pub command: std::process::Command,
}

/// Result of starting a configured process manager.
#[derive(Debug)]
pub enum ProcessStartOutcome {
    /// Startup and any requested client view completed in-process.
    Completed,
    /// A follow-mode command is ready to replace the CLI process.
    Exec(ShellCommand),
}

/// Error indicating that secrets need to be prompted for interactively.
/// This is used to signal the CLI to stop the TUI and prompt for secrets.
#[derive(Debug)]
pub enum SecretsPromptSource {
    Project,
    Cachix {
        devenv_root: PathBuf,
        secret_name: String,
    },
}

#[derive(Debug, miette::Diagnostic)]
#[diagnostic(
    code(devenv::secrets_need_prompting),
    help("Run `devenv shell` to set the missing secrets.")
)]
pub struct SecretsNeedPrompting {
    pub provider: Option<String>,
    pub profile: Option<String>,
    pub missing: Vec<String>,
    pub source: SecretsPromptSource,
}

impl std::fmt::Display for SecretsNeedPrompting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Missing required secrets: {}", self.missing.join(", "))
    }
}

impl std::error::Error for SecretsNeedPrompting {}

pub type ResolvedSecrets = secretspec::Resolved<HashMap<String, String>>;

const CACHIX_SECRETSPEC_PROFILE: &str = "default";

/// Load devenv's built-in SecretSpec manifest for the Cachix auth token.
///
/// SecretSpec currently exposes file-based loading only. The manifest is
/// materialized briefly in the project root so relative provider paths keep
/// resolving against that root, then removed after SecretSpec has loaded it.
pub fn load_cachix_secretspec(
    devenv_root: &Path,
    secret_name: &str,
) -> Result<secretspec::Secrets> {
    if !is_valid_secret_name(secret_name) {
        bail!(
            "Invalid secretspec.cachix_auth_token secret name '{secret_name}': \
             use only letters, numbers, and underscores, and do not start with a number"
        );
    }

    let manifest = format!(
        r#"[project]
name = "devenv-cachix"
revision = "1.0"
require_reason = false

[profiles.{CACHIX_SECRETSPEC_PROFILE}]
{secret_name} = {{ description = "Cachix authentication token", required = true }}
"#
    );
    let mut file = tempfile::Builder::new()
        .prefix(".devenv-cachix-secretspec-")
        .suffix(".toml")
        .tempfile_in(devenv_root)
        .into_diagnostic()
        .wrap_err("Failed to create the built-in Cachix SecretSpec manifest")?;
    file.write_all(manifest.as_bytes())
        .into_diagnostic()
        .wrap_err("Failed to write the built-in Cachix SecretSpec manifest")?;

    let mut secrets = secretspec::Secrets::load_from(file.path())
        .into_diagnostic()
        .wrap_err("Failed to load the built-in Cachix SecretSpec manifest")?;
    secrets.set_profile(CACHIX_SECRETSPEC_PROFILE);
    Ok(secrets)
}

fn is_valid_secret_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

pub struct Devenv {
    /// The options this instance was built from.
    options: DevenvOptions,

    /// Aggregated, immutable configuration shared with the backend via
    /// `Arc<NixConfig>`.
    pub config: Arc<NixConfig>,

    backend: Backend<dyn Evaluator>,

    cachix_manager: Arc<CachixManager>,
    /// Idempotent cachix runtime setup. Populated by [`Devenv::setup_cachix`]
    /// the first time a realizing command runs. `None` inside means
    /// cachix is offline/disabled or the user has no `config.cachix.push`
    /// — the cell is still set so subsequent calls are a single atomic
    /// load.
    cachix: OnceCell<Option<cachix::CachixIntegration>>,

    // All kinds of paths
    devenv_root: PathBuf,
    devenv_dotfile: PathBuf,
    devenv_state: Option<PathBuf>,
    // Where to run the interactive shell / `-- cmd`. See `DevenvOptions::shell_cwd`.
    shell_cwd: Option<PathBuf>,
    devenv_dot_gc: PathBuf,
    devenv_home_gc: PathBuf,
    devenv_tmp: PathBuf,
    devenv_runtime: PathBuf,
    process_runtime_dir: SyncOnceCell<PathBuf>,

    has_processes: OnceCell<bool>,

    // Cached DevEnv result from get_dev_environment_inner, used by up() to avoid
    // redundant activity wrapping when prepare_shell is called later. Unlike the
    // other one-time state, this must be replaceable after enter-shell tasks because
    // those tasks can create or mutate inputs such as dotenv files.
    dev_env_cache: std::sync::RwLock<Option<DevEnv>>,

    // Eval-cache pool (framework layer concern, used by backends)
    eval_cache_pool: Arc<OnceCell<Arc<std::sync::RwLock<SqlitePool>>>>,

    // Inputs contributed by evaluation extensions. Retained here so shell
    // lifecycle phases can validate the exact inputs used by evaluation.
    eval_inputs: Arc<devenv_eval_cache::EvalInputTracker>,

    // Secretspec resolved data to pass to Nix
    secretspec: OnceCell<ResolvedSecrets>,
    secretspec_redactor: Option<secretspec::Redactor>,
    secret_files: crate::secret_files::SecretFiles,
    // Port allocator shared with the backend for holding port reservations.
    port_allocator: Arc<PortAllocator>,

    // Root owner for the native manager started in-process by `devenv test`.
    native_api_server: OnceCell<tasks::NativeApiServer>,

    // Shutdown handle for coordinated shutdown
    shutdown: Arc<tokio_shutdown::Shutdown>,

    // Task-exported env vars (e.g., PATH with venv/bin, VIRTUAL_ENV) set by
    // run_enter_shell_tasks(). Injected into the bash script by prepare_shell()
    // so they take effect AFTER the Nix shell env is applied.
    task_exports: std::sync::Mutex<BTreeMap<String, String>>,

    // Task messages to display when entering the shell, set by
    // run_enter_shell_tasks(). Injected as echo statements into the bash script.
    task_messages: std::sync::Mutex<Vec<String>>,
}

/// Sanitize profile name to be filesystem-safe
fn sanitize_profile_name(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '/' | '\\' | ' ' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c => c,
        })
        .collect()
}

/// Compute the profile directory suffix for state isolation
fn compute_profile_dir_suffix(profiles: &[String]) -> Option<String> {
    if profiles.is_empty() {
        None
    } else {
        let mut sorted: Vec<String> = profiles.iter().map(|p| sanitize_profile_name(p)).collect();
        sorted.sort();
        Some(format!("profiles/{}", sorted.join("-")))
    }
}

fn cachix_netrc_path(runtime_dir: &Path, process_id: u32) -> Result<PathBuf> {
    std::path::absolute(devenv_core::cachix::managed_netrc_path(
        runtime_dir,
        process_id,
    ))
    .into_diagnostic()
    .wrap_err("Failed to resolve the Cachix netrc path")
}

/// Machine installation can retain provider credentials for the duration of
/// several concurrent jobs. Disable process and child-process core dumps
/// before resolving those credentials so a crash cannot persist them to a
/// core file. Lowering both limits is intentionally irreversible for this CLI
/// invocation.
fn disable_core_dumps_for_secret_operation() -> Result<()> {
    #[cfg(unix)]
    {
        use nix::sys::resource::{Resource, setrlimit};

        setrlimit(Resource::RLIMIT_CORE, 0, 0)
            .into_diagnostic()
            .wrap_err("Failed to disable core dumps before resolving machine secrets")?;
    }
    Ok(())
}

impl Devenv {
    pub async fn new(
        options: DevenvOptions,
        shutdown: Arc<tokio_shutdown::Shutdown>,
    ) -> Result<Self> {
        let retained_options = options.clone();
        let devenv_home = devenv_core::paths::resolve_home()?;
        let cachix_trusted_keys = devenv_home.join("cachix_trusted_keys.json");
        let devenv_home_gc = devenv_home.join("gc");

        let devenv_dotfile = options
            .resolve_dotfile()
            .expect("Failed to resolve devenv dotfile path");

        let devenv_root = {
            let root = options.devenv_root.unwrap_or_else(|| {
                std::env::current_dir().expect("Failed to get current directory")
            });
            std::fs::canonicalize(&root).unwrap_or(root)
        };
        let lock_file = devenv_root.join(DEFAULT_LOCK_FILE);

        let nix_settings = options.nix_settings;
        let shell_settings = options.shell_settings;
        let cache_settings = options.cache_settings;
        let secret_settings = options.secret_settings;
        let expose_secretspec_values_to_nix = options.expose_secretspec_values_to_nix;
        let secret_files = crate::secret_files::SecretFiles::new(options.secretspec_file_owner);
        let devenv_dot_gc = devenv_dotfile.join("gc");

        // TMPDIR for build artifacts - should NOT use XDG_RUNTIME_DIR as that's
        // a small tmpfs meant for runtime files (sockets), not build artifacts
        let devenv_tmp =
            PathBuf::from(std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".to_string()));

        let devenv_runtime = devenv_core::paths::resolve_runtime_dir(&devenv_dotfile);

        // DEVENV_HOME is user-controllable, so surface a diagnostic rather than
        // panicking when it points somewhere unwritable or non-directory.
        tokio::fs::create_dir_all(&devenv_home)
            .await
            .into_diagnostic()
            .wrap_err_with(|| {
                format!(
                    "failed to create devenv home directory: {}",
                    devenv_home.display()
                )
            })?;
        tokio::fs::create_dir_all(&devenv_home_gc)
            .await
            .into_diagnostic()
            .wrap_err_with(|| {
                format!(
                    "failed to create devenv GC roots directory: {}",
                    devenv_home_gc.display()
                )
            })?;

        // Create DevenvPaths struct
        let paths = DevenvPaths {
            root: devenv_root.clone(),
            lock_file,
            dotfile: devenv_dotfile.clone(),
            dot_gc: devenv_dot_gc.clone(),
            home_gc: devenv_home_gc.clone(),
            tmp: devenv_tmp.clone(),
            runtime: devenv_runtime.clone(),
            state: options.devenv_state.clone(),
            git_root: options.git_root.clone(),
        };

        let config = Arc::new(NixConfig {
            paths: paths.clone(),
            inputs: options.inputs.clone(),
            input_overrides: options.input_overrides.clone(),
            nix: nix_settings.clone(),
            cache: cache_settings.clone(),
            nixpkgs: options.nixpkgs_config.clone(),
        });

        // Create eval-cache pool (framework layer concern, used by backends)
        let eval_cache_pool = Arc::new(OnceCell::new());

        // Create port allocator shared with backend for holding port reservations
        let port_allocator = Arc::new(PortAllocator::new());

        if options.require_project_file
            && options.input_overrides.nix_module_options.is_empty()
            && !options.from_external
            && !devenv_root.join("devenv.nix").exists()
        {
            bail!(indoc::indoc! {"
            File devenv.nix does not exist. To get started, run:

                $ devenv init
            "});
        }

        fs::create_dir_all(&devenv_dot_gc)
            .await
            .map_err(|e| miette::miette!("Failed to create {}: {}", devenv_dot_gc.display(), e))?;
        util::write_file_with_lock(
            devenv_dotfile.join("imports.txt"),
            options.imports.join("\n"),
        )
        .await?;
        devenv_core::paths::create_runtime_dir(&devenv_runtime)?;
        // A managed netrc holds the Cachix auth token, and outlives any
        // devenv that was killed before it could clean up after itself.
        devenv_core::cachix::reap_stale_netrc_files(&devenv_runtime);

        if cache_settings.eval_cache {
            eval_cache_pool
                .get_or_try_init(|| async {
                    let db_path = devenv_dotfile.join(devenv_eval_cache::DB_FILENAME);
                    let pool = devenv_eval_cache::db::open(db_path).await.map_err(|e| {
                        miette::miette!("Failed to initialize eval cache database: {}", e)
                    })?;
                    Ok::<_, miette::Report>(Arc::new(std::sync::RwLock::new(pool)))
                })
                .await?;
        }

        let mut secretspec_cell: OnceCell<ResolvedSecrets> = OnceCell::new();
        let mut secretspec_as_paths = HashSet::new();
        let mut secretspec_redactor = None;
        if !expose_secretspec_values_to_nix {
            disable_core_dumps_for_secret_operation()?;
        }
        // Machine installs may choose target-side SecretSpec resolution. Do
        // not contact the workstation's provider until machines_install has
        // inspected the evaluated per-machine execution mode. Local-mode
        // installs resolve on demand there; target-only installs never expose
        // provider credentials or values to this process.
        if expose_secretspec_values_to_nix {
            resolve_secretspec_into(
                &devenv_root,
                &secret_settings,
                &mut secretspec_cell,
                &mut secretspec_as_paths,
                options
                    .redact_shell_output
                    .then_some(&mut secretspec_redactor),
                &secret_files,
            )?;
        }
        let secretspec_provider_override = secret_settings
            .secretspec
            .as_ref()
            .and_then(|config| config.provider.as_deref());
        let secretspec_global_profile = if secretspec_cell.get().is_none()
            && secret_settings
                .secretspec
                .as_ref()
                .is_some_and(|config| config.enable && config.profile.is_none())
        {
            load_secretspec_global_profile()?
        } else {
            None
        };
        // Nix still needs to know secretspec is enabled when nothing was
        // resolved here, so a target-only install keeps its profile/provider.
        let secretspec_data = secretspec_cell
            .get()
            .map(|resolved| {
                secretspec_data_for_nix(
                    resolved,
                    secretspec_provider_override,
                    expose_secretspec_values_to_nix,
                )
            })
            .or_else(|| {
                let config = secret_settings.secretspec.as_ref()?;
                config.enable.then(|| SecretspecData {
                    // Secret values stay hidden for machine installs, but
                    // profile selection is non-secret evaluation metadata.
                    // Preserve the same default/global selection that the
                    // later local resolution will use.
                    profile: Some(effective_secretspec_profile(
                        config,
                        secretspec_global_profile.as_deref(),
                    )),
                    provider: config.provider.clone(),
                    secrets: Default::default(),
                })
            });

        // Create the cachix manager after secretspec so a secretspec secret
        // can authenticate pulls (netrc) and pushes (daemon env) even when
        // `CACHIX_AUTH_TOKEN` isn't exported into the environment.
        //
        // An omitted setting preserves the original opportunistic lookup from
        // the project manifest. `false` disables that lookup. `true` or a
        // string additionally makes the built-in secret required when the
        // environment does not already provide the token.
        let cachix_auth_token_setting = secret_settings
            .secretspec
            .as_ref()
            .and_then(|config| config.cachix_auth_token.as_ref());
        let cachix_auth_token_secret = match cachix_auth_token_setting {
            Some(CachixAuthToken::Enabled(false)) => None,
            Some(setting) => setting.secret_name(),
            None => Some(CACHIX_AUTH_TOKEN_ENV),
        };
        let project_cachix_auth_token = secretspec_cell
            .get()
            .and_then(|resolved| project_cachix_auth_token(&secret_settings, resolved));
        let require_builtin_cachix_auth_token = secret_settings
            .secretspec
            .as_ref()
            .is_some_and(|config| config.enable)
            && cachix_auth_token_setting.is_some_and(CachixAuthToken::is_required);
        let cachix_auth_token = if project_cachix_auth_token.is_some()
            || env::var(CACHIX_AUTH_TOKEN_ENV).is_ok_and(|token| !token.is_empty())
            || !require_builtin_cachix_auth_token
        {
            project_cachix_auth_token
        } else {
            let secret_name = cachix_auth_token_secret
                .expect("a required Cachix auth token setting has a secret name");
            resolve_builtin_cachix_auth_token(&devenv_root, &secret_settings, secret_name)?
        };
        let cachix_paths = CachixPaths {
            trusted_keys: cachix_trusted_keys,
            // The managed netrc ends up holding credentials copied out of
            // Nix's global netrc, so keep it in the runtime directory rather
            // than the project tree, and make it per-process: concurrent
            // devenv invocations in one project would otherwise truncate and
            // delete each other's file while Nix is still reading it.
            // Nix requires `netrc-file` to be absolute, while an explicitly
            // configured XDG_RUNTIME_DIR may be relative.
            netrc: cachix_netrc_path(&devenv_runtime, std::process::id())?,
            daemon_socket: None,
        };
        let cachix_manager = Arc::new(CachixManager::new(cachix_paths, cachix_auth_token));
        if !expose_secretspec_values_to_nix {
            cachix_manager.enable_deferred_auth();
        }

        let store_settings = match cachix_manager.store_settings(None).await {
            Ok(settings) => settings,
            Err(e) => {
                warn!(
                    error = %e,
                    "failed to prepare the cachix netrc, private caches may fail to authenticate"
                );
                Default::default()
            }
        };

        let (backend, eval_inputs) = match nix_settings.backend {
            NixBackendType::Nix => {
                // Phase 1: bring up Nix, open the store, build settings,
                // validate the lock against a transient eval state, then
                // drop it before phase 2 builds the long-lived one.
                let gc_registration = crate::backend::init_nix(&nix_settings, &store_settings)?;
                let store = crate::backend::open_store(&store_settings)?;
                let (flake_settings, fetchers_settings) = crate::backend::build_settings()?;

                // Install the activity logger before locking.
                let logger_setup = devenv_nix_backend::logger::setup_nix_logger()
                    .wrap_err("Failed to set up activity logger")?;

                let fingerprint =
                    devenv_nix_backend::lock::with_lock_scope(&logger_setup.bridge, || {
                        let eval_state = devenv_nix_backend::lock::build_eval_state(
                            &store,
                            &paths.root,
                            &flake_settings,
                            nix_settings.refresh_fetchers,
                        )?;
                        devenv_nix_backend::lock::validate_and_load(
                            &eval_state,
                            &store,
                            &fetchers_settings,
                            &flake_settings,
                            &paths.root,
                            &paths.lock_file,
                            &options.inputs,
                        )
                    })?;

                let bootstrap_args = Arc::new(build_bootstrap_args(
                    &config,
                    &options.imports,
                    &shell_settings.profiles,
                    options.from_external,
                    options.require_version_match,
                    options.is_testing,
                    secretspec_data.as_ref(),
                    &fingerprint,
                )?);

                // Compose evaluation extensions outside the backend. Plugins
                // contribute executable primops and replayable resources while
                // sharing one native file/env dependency tracker.
                let mut eval_setup = devenv_nix_backend::NixEvalSetup::new();
                eval_setup
                    .install(devenv_nix_backend::DotenvPlugin::new(paths.root.clone()))
                    .install(devenv_nix_backend::PortAllocationPlugin::new(
                        port_allocator.clone(),
                    ));
                let eval_inputs = eval_setup.inputs();
                let (primops, eval_context) = eval_setup.finish();

                // Phase 2: long-lived backend.
                let cnix = devenv_nix_backend::NixCBackend::new(
                    paths.clone(),
                    nix_settings.clone(),
                    cache_settings.clone(),
                    &options.nixpkgs_config,
                    store,
                    flake_settings,
                    fetchers_settings,
                    gc_registration,
                    bootstrap_args.clone(),
                    primops,
                    eval_context,
                    Some(eval_cache_pool.clone()),
                    logger_setup,
                )?;
                (
                    Backend::<dyn Evaluator>::new(
                        Arc::new(cnix) as Arc<dyn Evaluator>,
                        bootstrap_args,
                    ),
                    eval_inputs,
                )
            }
        };

        Ok(Self {
            options: retained_options,
            devenv_root,
            devenv_dotfile,
            devenv_state: options.devenv_state,
            shell_cwd: options.shell_cwd,
            devenv_dot_gc,
            devenv_home_gc,
            devenv_tmp,
            devenv_runtime,
            process_runtime_dir: SyncOnceCell::new(),
            config,
            backend,
            cachix_manager,
            cachix: OnceCell::new(),
            has_processes: OnceCell::new(),
            dev_env_cache: std::sync::RwLock::new(None),
            eval_cache_pool,
            eval_inputs,
            secretspec: secretspec_cell,
            secretspec_redactor,
            secret_files,
            port_allocator,
            native_api_server: OnceCell::new(),
            shutdown,
            task_exports: std::sync::Mutex::new(BTreeMap::new()),
            task_messages: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub fn processes_log(&self) -> PathBuf {
        self.devenv_dotfile.join("processes.log")
    }

    /// Legacy external-manager PID marker retained for compatibility.
    pub fn processes_pid(&self) -> PathBuf {
        self.devenv_dotfile.join("processes.pid")
    }

    pub fn external_process_manager_state_exists(&self) -> bool {
        processes::ExternalManager::state_exists(
            &self.devenv_dotfile,
            &self.devenv_runtime.join(processes::PROCESSES_DIR),
        )
    }

    fn external_process_manager_control(&self) -> processes::ExternalManager {
        processes::ExternalManager::control(
            self.devenv_dotfile.clone(),
            self.devenv_runtime.join(processes::PROCESSES_DIR),
        )
    }

    async fn processes_running(&self) -> bool {
        if self.external_process_manager_state_exists() {
            let manager = self.external_process_manager_control();
            if manager.is_running().await {
                return true;
            }
        }

        let socket_path = self.devenv_runtime.join("pc.sock");
        let Ok(meta) = fs::metadata(&socket_path).await else {
            return false;
        };
        if !meta.file_type().is_socket() {
            return false;
        }

        matches!(
            tokio::time::timeout(
                std::time::Duration::from_millis(200),
                UnixStream::connect(&socket_path),
            )
            .await,
            Ok(Ok(_))
        )
    }

    pub fn paths(&self) -> DevenvPaths {
        DevenvPaths {
            root: self.devenv_root.clone(),
            lock_file: self.config.paths.lock_file.clone(),
            dotfile: self.devenv_dotfile.clone(),
            dot_gc: self.devenv_dot_gc.clone(),
            home_gc: self.devenv_home_gc.clone(),
            tmp: self.devenv_tmp.clone(),
            runtime: self.devenv_runtime.clone(),
            state: self.devenv_state.clone(),
            git_root: self.options.git_root.clone(),
        }
    }

    /// Get the root directory of the devenv project (where devenv.nix is located)
    pub fn root(&self) -> &Path {
        &self.devenv_root
    }

    /// Get the path to the .devenv directory
    pub fn dotfile(&self) -> &Path {
        &self.devenv_dotfile
    }

    /// Directory the interactive shell / `-- cmd` should run in, when the
    /// project root was discovered in a parent directory.
    pub fn shell_cwd(&self) -> Option<&Path> {
        self.shell_cwd.as_deref()
    }

    /// Keep anonymous files alive after exporting their paths or exec'ing a
    /// command, until the consuming process exits.
    pub fn handoff_secret_files(&self) -> Result<()> {
        self.secret_files.handoff()
    }

    /// The options this instance was built from.
    pub fn options(&self) -> &DevenvOptions {
        &self.options
    }

    /// Shutdown handle shared with the CLI's signal handling.
    pub fn shutdown(&self) -> Arc<tokio_shutdown::Shutdown> {
        Arc::clone(&self.shutdown)
    }

    /// Get the process runtime directory, creating it on first access.
    fn process_runtime_dir(&self) -> Result<&PathBuf> {
        self.process_runtime_dir
            .get_or_try_init(|| processes::get_process_runtime_dir(&self.devenv_runtime))
    }

    fn proxy_owner(&self) -> String {
        self.devenv_dotfile.to_string_lossy().into_owned()
    }

    async fn reconcile_proxy_routes(
        &self,
        task_configs: &mut [tasks::TaskConfig],
        envs: &HashMap<String, String>,
        frontend: Option<&tokio::sync::mpsc::Sender<FrontendCommand>>,
    ) -> Result<()> {
        let enabled = self
            .backend
            .eval_devenv(&["processProxyEnabled"])
            .await
            .wrap_err("failed to evaluate whether the localhost proxy is enabled")?;
        let enabled: bool = serde_json::from_str(&enabled)
            .into_diagnostic()
            .wrap_err("process.proxy.enable is not a boolean")?;
        if !enabled {
            // Reconcile a previous enabled configuration without starting the
            // shared proxy when it is not already running.
            crate::proxy::clear(&self.proxy_owner());
            return Ok(());
        }

        let configured_name = self
            .backend
            .eval_devenv(&["devenv.config.name"])
            .await
            .wrap_err("failed to evaluate the project name for localhost proxy routes")?;
        let project_name: Option<String> = serde_json::from_str(&configured_name)
            .into_diagnostic()
            .wrap_err("project name is not a string")?;
        let project_name = crate::proxy::project_name(project_name, &self.devenv_root)?;
        let owner = self.proxy_owner();
        let mut routes = crate::proxy::project_routes(&project_name, &owner, task_configs)?;
        crate::proxy::prepare_https(&mut routes, task_configs, envs, frontend).await?;
        crate::proxy::reconcile(&owner, routes, frontend).await
    }

    /// Build a `tasks::Config` with common fields filled in.
    ///
    /// The bash path is resolved here rather than passed in: process tasks with
    /// exec readiness probes spawn them via this binary, and an unset path makes
    /// every probe fail to spawn, hanging any `@ready` dependency (#3030).
    async fn make_task_config(
        &self,
        roots: Vec<String>,
        tasks: Vec<tasks::TaskConfig>,
        run_mode: devenv_tasks::RunMode,
        env: HashMap<String, String>,
    ) -> Result<tasks::Config> {
        let runtime_dir = self.process_runtime_dir()?.clone();
        let bash = self.get_bash_path().await?;
        Ok(tasks::Config {
            roots,
            tasks,
            run_mode,
            runtime_dir,
            cache_dir: self.devenv_state_dir(),
            sudo_context: None,
            env,
            bash,
            ignore_process_deps: false,
            exit_on_idle: Some(false),
            supervisor: devenv_processes::SupervisionMode::Native,
            capability_broker: None,
        })
    }

    pub fn native_manager_pid_file(&self) -> PathBuf {
        self.process_runtime_dir()
            .map(|dir| dir.join("native-manager.pid"))
            .unwrap_or_else(|_| self.devenv_dotfile.join("native-manager.pid"))
    }

    /// Whether a native process manager is currently running for this project.
    /// Used to decide between talking to it over the socket and cold-starting
    /// one; callers must tolerate the manager appearing or vanishing between
    /// this check and the follow-up action (both paths fail or attach safely).
    pub async fn native_manager_running(&self) -> bool {
        matches!(
            processes::check_pid_file(&self.native_manager_pid_file()).await,
            Ok(processes::PidStatus::Running(_))
        )
    }

    /// Names of processes that `devenv up` should start: process tasks whose
    /// `start.enable` is true; only an explicit `start.enable = false` is
    /// excluded. A missing `process` config counts as enabled — matching
    /// `StartConfig::default()`, `build_process_config`, and
    /// `resolve_launch_processes` (`is_none_or`), so the default launch set
    /// here agrees with the cold-start and named paths.
    fn up_enabled_process_names(task_configs: &[tasks::TaskConfig]) -> Vec<String> {
        task_configs
            .iter()
            .filter_map(|t| {
                let name = t.name.strip_prefix(devenv_tasks::PROCESS_TASK_PREFIX)?;
                let enabled = t.process.as_ref().is_none_or(|p| p.start.enable);
                enabled.then(|| name.to_string())
            })
            .collect()
    }

    /// Process task roots for a cold native-manager start. A bare `up` (empty
    /// `requested`) keeps every process task as a root so disabled processes are
    /// still registered as not-started. An explicit subset uses only the
    /// requested names as roots; `RunMode::Before` then pulls just their
    /// prerequisites instead of scheduling unrelated process dependency chains.
    /// Narrowing the roots only limits what *runs*: the scheduler keeps every
    /// configured process in its task graph, so a later `devenv processes start
    /// <other>` or a plain `devenv up` still resolves them rather than rejecting
    /// them as unknown.
    fn process_roots_for_launch(
        task_configs: &[tasks::TaskConfig],
        requested: &[String],
    ) -> Vec<String> {
        let requested_set: HashSet<&str> = requested.iter().map(String::as_str).collect();

        task_configs
            .iter()
            .filter_map(|t| {
                let name = t.name.strip_prefix(devenv_tasks::PROCESS_TASK_PREFIX)?;
                (requested_set.is_empty() || requested_set.contains(name)).then(|| t.name.clone())
            })
            .collect()
    }

    /// Single decision point for which processes `devenv up` launches:
    /// explicitly named processes always start, even with `start.enable =
    /// false` (their configs are force-enabled here so the cold start, the
    /// spawned daemon, and the attach path all agree — the daemon side
    /// re-asserts the same rule in `Tasks::start_with_deps`); with no names,
    /// the up-enabled default set is used and `start.enable = false`
    /// processes are excluded (cold start still registers them so they
    /// appear as not started).
    ///
    /// With names, the launch set is the named processes plus the
    /// configured-enabled processes in their dependency closure (a cold
    /// `devenv up api` still brings up the database `api` needs), and every
    /// other process is force-disabled so it cannot launch merely because it
    /// exists in the config. The cold-start roots are selected separately by
    /// `process_roots_for_launch`, so explicit subset starts do not schedule
    /// unrelated process dependency chains.
    /// Bails when a requested name is not in the configuration.
    fn resolve_launch_processes(
        task_configs: &mut [tasks::TaskConfig],
        requested: &[String],
    ) -> Result<Vec<String>> {
        if requested.is_empty() {
            return Ok(Self::up_enabled_process_names(task_configs));
        }

        // Keep the caller's order while ensuring a repeated CLI argument can
        // never become a second scheduler root or a duplicate outcome entry.
        let mut seen = HashSet::new();
        let requested: Vec<String> = requested
            .iter()
            .filter(|name| seen.insert(name.as_str()))
            .cloned()
            .collect();

        // Validate explicit `devenv up <name>` requests against the
        // configuration so a typo fails loudly here — before any cold start,
        // daemon spawn, or attach.
        let known: HashSet<&str> = task_configs
            .iter()
            .filter_map(|t| t.name.strip_prefix(devenv_tasks::PROCESS_TASK_PREFIX))
            .collect();
        let unknown: Vec<&str> = requested
            .iter()
            .map(String::as_str)
            .filter(|n| !known.contains(n))
            .collect();
        if !unknown.is_empty() {
            bail!(
                "Process(es) not found in configuration: {}",
                unknown.join(", ")
            );
        }

        // Dependency closure of the requested processes, traversing `after`
        // edges, reversed `before` edges and reversed `wantedBy` (the
        // scheduler selects wanted tasks too) through tasks of every type
        // (a process may depend on a oneshot that depends on a process).
        // `@kind` suffixes are stripped: the closure asks "which tasks does
        // this launch need", not how readiness is judged.
        let dep_name = |dep: &str| -> String {
            dep.rsplit_once('@')
                .map(|(name, _)| name)
                .unwrap_or(dep)
                .to_string()
        };
        let mut edges: HashMap<String, Vec<String>> = HashMap::new();
        for t in task_configs.iter() {
            edges
                .entry(t.name.clone())
                .or_default()
                .extend(t.after.iter().map(|d| dep_name(d)));
            for b in &t.before {
                edges.entry(dep_name(b)).or_default().push(t.name.clone());
            }
            for w in t.wanted_by.iter().flatten() {
                edges.entry(w.clone()).or_default().push(t.name.clone());
            }
        }
        let mut needed: HashSet<String> = HashSet::new();
        let mut queue: Vec<String> = requested
            .iter()
            .map(|p| format!("{}{}", devenv_tasks::PROCESS_TASK_PREFIX, p))
            .collect();
        while let Some(name) = queue.pop() {
            if !needed.insert(name.clone()) {
                continue;
            }
            if let Some(deps) = edges.get(&name) {
                queue.extend(deps.iter().cloned());
            }
        }

        for t in task_configs.iter_mut() {
            let Some(name) = t.name.strip_prefix(devenv_tasks::PROCESS_TASK_PREFIX) else {
                continue;
            };
            let requested_here = requested.iter().any(|r| r == name);
            // Default `StartConfig.enable` is true and `build_process_config`
            // falls back to the default config, so the `None` shape counts as
            // enabled.
            let configured_enabled = t.process.as_ref().is_none_or(|p| p.start.enable);
            let enable = requested_here || (needed.contains(&t.name) && configured_enabled);
            t.process.get_or_insert_with(Default::default).start.enable = enable;
        }

        Ok(requested)
    }

    /// Map a manager process phase to the TUI's process status.
    fn phase_to_process_status(phase: processes::ProcessPhase) -> devenv_activity::ProcessStatus {
        use devenv_activity::ProcessStatus as S;
        use processes::ProcessPhase as P;
        match phase {
            P::NotStarted => S::NotStarted,
            P::Stopped => S::Stopped,
            P::Waiting => S::Waiting,
            P::Starting => S::Starting,
            P::Ready => S::Ready,
            P::Stopping => S::Stopping,
            P::Exited => S::Exited,
            P::GaveUp => S::GaveUp,
        }
    }

    /// Attach to a running native manager and ask its scheduler to bring the
    /// given processes up. `names` must already be resolved through
    /// `resolve_launch_processes`.
    ///
    /// Dependency ordering and readiness-waiting are delegated to the daemon's
    /// own task scheduler over the control socket (`ApiRequest::Start`): it owns
    /// the live task graph, so `after`/`before` ordering, already-running
    /// dependencies, and out-of-subset dependencies are all resolved exactly
    /// like the cold-start path — the CLI no longer re-derives them.
    ///
    /// The reply reports requested names and automatically started prerequisites
    /// as scheduled, skipped (already running or pending), unknown (the manager
    /// was started with a different configuration), or failed. Unknown and
    /// failed names bail; so does a reply where
    /// nothing was scheduled or skipped, so `devenv up` exits nonzero when it
    /// acted on nothing.
    async fn attach_start_up_processes(&self, names: &[String]) -> Result<()> {
        // The daemon answers `Start` only after the full before-process task
        // DAG and process launches complete, which is legitimately unbounded
        // user work, so only the connect/send phase is bounded; the reply is
        // raced against Ctrl-C so the first interrupt is never dead.
        let token = self.shutdown.cancellation_token();
        let start_request = processes::ApiRequest::Start {
            names: names.to_vec(),
        };
        let response = Self::await_start_response_or_interrupt(
            token.cancelled(),
            self.native_api_request_bounded_connect(
                &start_request,
                std::time::Duration::from_secs(10),
            ),
        )
        .await?;
        match response {
            processes::ApiResponse::Start { outcome } => {
                if !outcome.unknown.is_empty() {
                    bail!(
                        "Process(es) not known to the running process manager (it was started with a different configuration): {}. {}",
                        outcome.unknown.join(", "),
                        RESTART_FOR_CONFIG_GUIDANCE
                    );
                }
                if !outcome.failed.is_empty() {
                    bail!(
                        "Failed to schedule process(es): {}",
                        outcome.failed.join(", ")
                    );
                }
                if !outcome.scheduled.is_empty() {
                    message(
                        ActivityLevel::Info,
                        format!("Scheduled: {}", outcome.scheduled.join(", ")),
                    );
                }
                // "or waiting": a skipped name may be parked Waiting on an
                // unmet dependency rather than actually running.
                if !outcome.skipped.is_empty() {
                    message(
                        ActivityLevel::Info,
                        format!("Already running or waiting: {}", outcome.skipped.join(", ")),
                    );
                }
                if outcome.scheduled.is_empty() && outcome.skipped.is_empty() {
                    bail!("No processes were started");
                }
            }
            // Legacy reply of an older daemon: bare success without a
            // classification to report.
            processes::ApiResponse::Ok => {
                message(ActivityLevel::Info, "attached to running process manager");
            }
            processes::ApiResponse::Error { message: msg } => {
                Self::bail_if_stale_daemon(&msg)?;
                bail!("Failed to start processes on running manager: {}", msg)
            }
            other => bail!("Unexpected response to start request: {:?}", other),
        }

        Ok(())
    }

    /// The running native manager that owns process tasks for `devenv tasks
    /// run`, if any.
    ///
    /// Without it the task runner starts `devenv:processes:*` dependencies
    /// itself, which crash-loops services that `devenv up` already supervises
    /// (#3137). With it, process tasks stay in the schedule with their typed
    /// edges, the owner starts the ones that are not running, and dependents
    /// are judged against the owner's live state. The task run never stops
    /// the owner's processes.
    async fn task_run_process_owner(&self) -> Result<Option<Arc<tasks::ProcessOwner>>> {
        if !self.native_manager_running().await {
            return Ok(None);
        }
        match tasks::ProcessOwner::connect(&self.native_socket_path()).await {
            Ok(owner) => Ok(Some(owner)),
            Err(error) => {
                Self::bail_if_stale_daemon(&error.to_string())?;
                Err(error.wrap_err("Failed to attach to the running process manager"))
            }
        }
    }

    /// Race a potentially long Start reply against client interruption. The
    /// response future owns only the client socket: dropping it disconnects
    /// the caller, while the daemon's per-connection task and scheduler-owned
    /// work continue independently.
    async fn await_start_response_or_interrupt<I, F>(
        interrupt: I,
        response: F,
    ) -> Result<processes::ApiResponse>
    where
        I: std::future::Future<Output = ()>,
        F: std::future::Future<Output = Result<processes::ApiResponse>>,
    {
        tokio::select! {
            _ = interrupt => bail!("interrupted"),
            result = response => result,
        }
    }

    async fn execute_attached_command(
        &self,
        command: processes::ProcessCommand,
    ) -> AttachedCommandCompletion {
        let request = match &command {
            processes::ProcessCommand::Restart(name) => {
                processes::ApiRequest::Restart { name: name.clone() }
            }
            processes::ProcessCommand::Stop(name) => {
                processes::ApiRequest::Stop { name: name.clone() }
            }
            processes::ProcessCommand::StopManager => {
                return AttachedCommandCompletion::StopManager(self.down().await);
            }
        };

        // The bound exceeds the daemon's worst case for stop/restart (5s
        // SIGTERM grace + 15s port release). This future is polled alongside
        // the attach stream, so a slow command cannot stall status or logs.
        let response = self
            .native_api_request_timeout(&request, std::time::Duration::from_secs(30))
            .await;
        AttachedCommandCompletion::Process { command, response }
    }

    /// Foreground view while attached to a running daemon: consume one
    /// streaming `Attach` connection and mirror process state, ports, and logs
    /// into the activity system under `parent`. Ctrl-C detaches cleanly
    /// (processes keep running); a stream EOF or error means the daemon went
    /// away and is an error. TUI restart/stop keybindings arrive on
    /// `frontend_event_rx` and are forwarded to the daemon as one-shot requests.
    async fn run_attached_view(
        &self,
        parent: &Activity,
        mut frontend_event_rx: Option<tokio::sync::mpsc::Receiver<FrontendEvent>>,
        frontend_command_tx: Option<tokio::sync::mpsc::Sender<FrontendCommand>>,
    ) -> Result<()> {
        let mut stream =
            Some(processes::NativeManagerClient::attach_stream(&self.native_socket_path()).await?);
        let token = self.shutdown.cancellation_token();
        let parent_id = parent.id();
        let mut procs: HashMap<String, devenv_activity::ActivityRef> = HashMap::new();
        let mut pending_command: Option<AttachedCommandFuture<'_>> = None;
        let mut active_command: Option<processes::ProcessCommand> = None;
        let mut queued_command: Option<processes::ProcessCommand> = None;
        let mut manager_stop_in_progress = false;

        // Tell the TUI we are attached so its Ctrl-C prompt offers detach vs
        // stop the manager instead of the in-process keep-running vs quit.
        if let Some(frontend_command_tx) = frontend_command_tx {
            let _ = frontend_command_tx
                .send(FrontendCommand::SetAttached(true))
                .await;
        }

        // Announce the attach as a child of the processes operation so it shows
        // in the tree (a standalone message with no parent is not rendered).
        async {
            message(
                ActivityLevel::Info,
                "Attached to the running process manager — Ctrl-C to detach or stop it",
            );
        }
        .in_activity(parent)
        .await;

        let detached = || message(ActivityLevel::Info, "detached, processes left running");

        fn upsert(
            procs: &mut HashMap<String, devenv_activity::ActivityRef>,
            parent_id: u64,
            info: &processes::ProcessInfo,
        ) {
            let activity = procs.entry(info.name.clone()).or_insert_with(|| {
                devenv_activity::start!(
                    Activity::process(&info.name)
                        .parent(Some(parent_id))
                        .ports(info.ports.clone()),
                    devenv.process.status = tracing::field::Empty,
                    devenv.process.restart_count = info.restart_count as u64,
                    devenv.process.supervisor_phase = tracing::field::Empty,
                    devenv.process.exit_status = tracing::field::Empty
                )
                .into_ref()
            });
            activity.set_status(Devenv::phase_to_process_status(info.phase));
        }

        loop {
            tokio::select! {
                _ = token.cancelled() => {
                    detached();
                    return Ok(());
                }
                event = async {
                    match frontend_event_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match event {
                        Some(FrontendEvent::Shell(_)) => {}
                        Some(FrontendEvent::Process(processes::ProcessCommand::StopManager)) => {
                            // Manager shutdown is a priority action. Cancel any
                            // one-shot request and discard stale per-process
                            // intent instead of waiting for its timeout.
                            queued_command = None;
                            active_command = Some(processes::ProcessCommand::StopManager);
                            pending_command = Some(Box::pin(
                                self.execute_attached_command(
                                    processes::ProcessCommand::StopManager,
                                ),
                            ));
                            manager_stop_in_progress = true;
                            frontend_event_rx = None;
                            async {
                                message(ActivityLevel::Info, "stopping the process manager");
                            }
                            .in_activity(parent)
                            .await;
                        }
                        Some(FrontendEvent::Process(cmd)) => {
                            // A repeated key press while the same operation is
                            // active is already represented by that operation.
                            if active_command
                                .as_ref()
                                .is_some_and(|active| same_process_command(active, &cmd))
                            {
                                queued_command = None;
                                continue;
                            }

                            if pending_command.is_none() {
                                active_command = Some(cmd.clone());
                                pending_command = Some(Box::pin(self.execute_attached_command(cmd)));
                            } else {
                                // Human input is an intent, not a work log. At
                                // most one follow-up is useful; newer input
                                // supersedes an older command not yet started.
                                queued_command = Some(cmd);
                            }
                        }
                        // A closed channel returns immediately forever, so
                        // disable this select arm and keep streaming.
                        None => frontend_event_rx = None,
                    }
                }
                completion = async {
                    match pending_command.as_mut() {
                        Some(command) => command.await,
                        None => std::future::pending().await,
                    }
                } => {
                    pending_command = None;
                    active_command = None;
                    match completion {
                        AttachedCommandCompletion::StopManager(result) => match result {
                            Ok(()) => {
                                async {
                                    message(ActivityLevel::Info, "process manager stopped");
                                }
                                .in_activity(parent)
                                .await;
                                return Ok(());
                            }
                            Err(e) => {
                                async {
                                    message(
                                        ActivityLevel::Error,
                                        format!("failed to stop the process manager: {e}"),
                                    );
                                }
                                .in_activity(parent)
                                .await;
                                return Err(e);
                            }
                        },
                        AttachedCommandCompletion::Process { command, response } => {
                            let (verb, name) = match &command {
                                processes::ProcessCommand::Restart(name) => ("restarted", name),
                                processes::ProcessCommand::Stop(name) => ("stopped", name),
                                processes::ProcessCommand::StopManager => unreachable!(),
                            };
                            match response {
                                Ok(processes::ApiResponse::Ok) => {
                                    async {
                                        message(
                                            ActivityLevel::Info,
                                            format!("process {name} {verb}"),
                                        );
                                    }
                                    .in_activity(parent)
                                    .await;
                                }
                                Ok(processes::ApiResponse::Error { message: m }) => {
                                    async {
                                        message(
                                            ActivityLevel::Error,
                                            format!("process command failed: {m}"),
                                        );
                                    }
                                    .in_activity(parent)
                                    .await;
                                }
                                Ok(other) => {
                                    async {
                                        message(
                                            ActivityLevel::Error,
                                            format!("unexpected response: {other:?}"),
                                        );
                                    }
                                    .in_activity(parent)
                                    .await;
                                }
                                Err(e) => {
                                    async {
                                        message(
                                            ActivityLevel::Error,
                                            format!("process command failed: {e}"),
                                        );
                                    }
                                    .in_activity(parent)
                                    .await;
                                }
                            }
                        }
                    }

                    if let Some(cmd) = queued_command.take() {
                        active_command = Some(cmd.clone());
                        pending_command = Some(Box::pin(self.execute_attached_command(cmd)));
                    }
                }
                ev = async {
                    match stream.as_mut() {
                        Some(stream) => stream.next().await,
                        None => std::future::pending().await,
                    }
                } => match ev {
                    Some(Ok(processes::AttachEvent::Snapshot { processes })) => {
                        for info in &processes {
                            upsert(&mut procs, parent_id, info);
                        }
                    }
                    Some(Ok(processes::AttachEvent::Status { info })) => {
                        upsert(&mut procs, parent_id, &info);
                    }
                    Some(Ok(processes::AttachEvent::Log { name, stream: log_stream, line })) => {
                        if let Some(activity) = procs.get(&name) {
                            match log_stream {
                                processes::LogStream::Stdout => activity.log(line),
                                processes::LogStream::Stderr => activity.error(line),
                            }
                        }
                    }
                    Some(Err(e)) => {
                        // Stopping the manager tears down the attach socket
                        // before the independent stop request observes process
                        // exit. Keep polling that request; its result is the
                        // authoritative outcome of the user action.
                        if manager_stop_in_progress {
                            stream = None;
                            continue;
                        }
                        // A Ctrl-C racing the stream teardown is a deliberate
                        // detach, not a daemon failure.
                        if token.is_cancelled() {
                            detached();
                            return Ok(());
                        }
                        Self::bail_if_stale_daemon(&e.to_string())?;
                        message(ActivityLevel::Error, "lost connection to the process manager");
                        return Err(e.wrap_err("attach stream failed"));
                    }
                    None => {
                        if manager_stop_in_progress {
                            stream = None;
                            continue;
                        }
                        if token.is_cancelled() {
                            detached();
                            return Ok(());
                        }
                        message(
                            ActivityLevel::Error,
                            "the process manager went away (stopped or crashed)",
                        );
                        bail!("process manager connection closed");
                    }
                }
            }
        }
    }

    /// Attach to an already-running process manager and stream a live view of
    /// its processes (status, ports, logs) until the user detaches with Ctrl-C,
    /// leaving the manager and its processes running. Unlike `devenv up`, this
    /// does not start any processes. Fails when no manager is running.
    pub async fn attach(
        &self,
        frontend_event_rx: Option<tokio::sync::mpsc::Receiver<FrontendEvent>>,
        frontend_command_tx: Option<tokio::sync::mpsc::Sender<FrontendCommand>>,
    ) -> Result<()> {
        let pid_file = self.native_manager_pid_file();
        let Ok(processes::PidStatus::Running(pid)) = processes::check_pid_file(&pid_file).await
        else {
            if self.external_process_manager_state_exists() {
                let adapter = self
                    .external_process_manager_control()
                    .require_operation(processes::ManagerOperation::DevenvAttach)
                    .await?;
                return Self::unsupported_external_client_operation(
                    adapter,
                    processes::ManagerOperation::DevenvAttach,
                );
            }
            bail!("No processes running. Start them with: devenv up -d");
        };
        processes::ManagerDescriptor::resolve("native", None, None)
            .require(processes::ManagerOperation::DevenvAttach)?;
        info!(%pid, "attached to running process manager");
        let parent = devenv_activity::start!(Activity::operation("Running processes").parent(None));
        self.run_attached_view(&parent, frontend_event_rx, frontend_command_tx)
            .await
    }

    /// Get the path to the .devenv/state directory
    pub fn devenv_state_dir(&self) -> PathBuf {
        self.devenv_dotfile.join("state")
    }

    /// Get the eval cache database pool, if initialized.
    ///
    /// The pool is initialized lazily during `assemble()` when eval caching is enabled.
    pub fn eval_cache_pool(&self) -> Option<SqlitePool> {
        self.eval_cache_pool
            .get()
            .map(|pool| pool.read().unwrap_or_else(|e| e.into_inner()).clone())
    }

    /// Get the bootstrap arguments built at startup.
    pub fn bootstrap_args(&self) -> &BootstrapArgs {
        self.backend.bootstrap_args()
    }

    /// Get the devenv-flavored backend adapter.
    pub fn backend(&self) -> &Backend<dyn Evaluator> {
        &self.backend
    }

    /// Typed handle to the C-Nix backend (when selected).
    pub fn cnix(&self) -> Option<&devenv_nix_backend::NixCBackend> {
        self.backend
            .as_concrete::<devenv_nix_backend::NixCBackend>()
    }

    fn require_cnix(&self) -> Result<&devenv_nix_backend::NixCBackend> {
        self.cnix()
            .ok_or_else(|| miette!("C-Nix backend required for this operation"))
    }

    /// Cachix setup is expensive (it evaluates the user's module), so
    /// it runs lazily here rather than eagerly in `Devenv::new`.
    /// Symptom of `Devenv` being a god struct — should be refactored
    /// later so cachix init lives in a per-command Nix-session type.
    pub async fn setup_cachix(&self) -> Result<()> {
        self.cachix
            .get_or_try_init(|| async {
                let Some(cnix) = self.cnix() else {
                    return Ok(None);
                };
                cachix::CachixIntegration::init(
                    cnix,
                    &self.cachix_manager,
                    &self.options.nix_settings,
                    &self.shutdown,
                )
                .await
            })
            .await?;
        Ok(())
    }

    /// Get the cache key for shell evaluation.
    ///
    /// This returns the same key that was used to cache the shell evaluation,
    /// which can be used to look up the file inputs that the shell depends on.
    ///
    /// The cache key includes the installed evaluation extensions' state.
    pub fn shell_cache_key(&self) -> Option<devenv_eval_cache::EvalCacheKey> {
        self.cnix().map(|backend| backend.cache_key("shell"))
    }

    pub async fn changelogs(&self) -> Result<Option<String>> {
        let changelog = crate::changelog::Changelog::new(&self.backend, &self.paths());
        changelog.show_all().await
    }

    /// Invalidate cached state for hot-reload.
    pub async fn invalidate_for_reload(&self) -> Result<()> {
        // The process manager may have started, stopped or reassigned ports
        // since the previous evaluation.
        self.port_allocator.clear_seeds();
        self.seed_running_ports().await;
        self.require_cnix()?.invalidate_eval_state()
    }

    pub async fn print_dev_env(&self, json: bool) -> Result<String> {
        let env = self.get_dev_environment(json).await?;
        let output = String::from_utf8(env.output.clone()).expect("Failed to convert env to utf-8");
        // Cache so that later callers (e.g. capture_shell_environment via
        // prepare_shell) reuse the result instead of re-evaluating.
        if !json {
            self.cache_dev_environment(env);
        }
        let dotenv = self.load_dotenv_environment().await?;
        if json {
            dotenv.merge_json(&output)
        } else {
            // Keep Nix activation first so it snapshots the caller's
            // PATH/XDG_DATA_DIRS before the runtime dotenv layer changes either.
            let mut activation = output;
            push_shell_fragment(&mut activation, &dotenv.activation_script());
            push_shell_fragment(&mut activation, &dotenv.message_script());
            Ok(activation)
        }
    }

    fn cache_dev_environment(&self, env: DevEnv) {
        *self.dev_env_cache.write().unwrap() = Some(env);
    }

    async fn cached_dev_environment(&self) -> Result<DevEnv> {
        if let Some(env) = self.dev_env_cache.read().unwrap().clone() {
            return Ok(env);
        }

        let env = self.get_dev_environment(false).await?;
        self.cache_dev_environment(env.clone());
        Ok(env)
    }

    async fn refresh_dev_environment(&self) -> Result<()> {
        // Enter-shell tasks may have changed inputs observed by Nix primops. Drop
        // both the cached devenv value and its EvalState before evaluating again;
        // without the eval cache there is no resource replay to invalidate them.
        self.require_cnix()?.invalidate_eval_state()?;
        let env = self.get_dev_environment_inner(false).await?;
        self.cache_dev_environment(env);
        Ok(())
    }

    async fn dotenv_config(&self) -> Result<DotenvConfig> {
        const ATTR: &str = "dotenvConfig";
        let activity = devenv_activity::start!(
            Activity::evaluate(format!("Reading {ATTR}")).level(ActivityLevel::Debug)
        );
        let json = self
            .require_cnix()?
            .eval_attr(ATTR, &activity)
            .await
            .wrap_err("Failed to evaluate dotenv configuration")?;
        serde_json::from_str(&json)
            .into_diagnostic()
            .wrap_err("Failed to parse dotenv configuration")
    }

    pub(crate) async fn load_dotenv_environment(&self) -> Result<DotenvEnvironment> {
        let config = self.dotenv_config().await?;
        DotenvEnvironment::load(&self.devenv_root, &config)
    }

    pub(crate) async fn dotenv_watch_paths(&self) -> Result<Vec<PathBuf>> {
        let config = self.dotenv_config().await?;
        Ok(config.watch_paths(&self.devenv_root))
    }

    /// Files whose changes alter the ports a running process manager assigns.
    /// The manager writes its PID file once it answers port queries and
    /// removes it on shutdown, so watching it re-evaluates the environment.
    pub(crate) fn process_manager_watch_paths(&self) -> Vec<PathBuf> {
        vec![self.native_manager_pid_file()]
    }

    pub async fn prepare_shell(
        &self,
        cmd: &Option<String>,
        args: &[String],
    ) -> Result<process::Command> {
        self.prepare_shell_with_script_dir(cmd, args, &self.devenv_dotfile)
            .await
    }

    #[instrument(name = "prepare_shell", skip(self, script_dir))]
    async fn prepare_shell_with_script_dir(
        &self,
        cmd: &Option<String>,
        args: &[String],
        script_dir: &Path,
    ) -> Result<process::Command> {
        // Reuse a DevEnv evaluated by `up()` phase 1 or an earlier
        // `prepare_shell` so we don't re-run "Configuring shell".
        let cached = self.cached_dev_environment().await?;
        let output = &cached.output;

        // Re-read the runtime dotenv layer after enter-shell tasks. The cached
        // Nix activation has also been refreshed so removals are reflected.
        let dotenv = self.load_dotenv_environment().await?;

        let bash = self.get_bash_path().await?;

        let mut shell_cmd = process::Command::new(&bash);

        // The Nix output ends with "exec bash" which would start a new shell without
        // the devenv environment. Strip it for ALL modes - we handle shell execution ourselves.
        let output_str = String::from_utf8_lossy(output);
        let shell_env = output_str
            .trim_end()
            .trim_end_matches("exec bash")
            .trim_end_matches("exec $SHELL")
            .to_string();

        // Determine target shell and dialect
        let dialect = create_dialect(&self.options.shell_settings.shell);
        let target_shell_path = if dialect.name() != "bash" {
            // Prefer the absolute path from the login-shell database (populated when the shell
            // was resolved via getpwuid). In stripped environments $SHELL and PATH may not
            // contain the shell's Nix store path, so resolve_shell_path would fail.
            let path = self
                .options
                .shell_settings
                .shell_path
                .as_ref()
                .filter(|p| p.exists())
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| resolve_shell_path(dialect.name()));
            Some(path)
        } else {
            None
        };

        // Build task exports string once (bash syntax, used in env scripts)
        let task_exports = {
            let exports = self.task_exports.lock().unwrap();
            format_shell_exports(&exports)
        };

        // Build task messages string (bash syntax, displayed before shell starts)
        let task_messages = {
            let messages = self.task_messages.lock().unwrap();
            BashDialect.format_task_messages(&messages)
        };
        let dotenv_activation = dotenv.activation_script();
        let dotenv_messages = dotenv.message_script();

        // For non-interactive commands, always use bash directly
        if let Some(cmd) = cmd {
            let mut script = bash_init_script(&shell_env);
            push_shell_fragment(&mut script, &dotenv_activation);
            push_shell_fragment(&mut script, &task_exports);
            push_shell_fragment(&mut script, &dotenv_messages);
            push_shell_fragment(&mut script, crate::shell_env::CD_INTO_SHELL_CWD);
            // Pass the command via args to avoid changing the script hash.
            // $1 expands before eval; `set --` hides the wrapper's positional parameters.
            // TODO(sander): Add a mode for raw shell source, like `bash -c`.
            // The exec prefix prevents command sequences such as `echo hello && echo bye`.
            script.push_str("\neval \"set --; exec $1\"\n");

            let escaped_args = args
                .iter()
                .map(|arg| shell_escape::escape(arg.into()))
                .collect::<Vec<_>>()
                .join(" ");

            let script_path = write_executable_script(script_dir, &script);
            shell_cmd.arg(&script_path);
            shell_cmd.arg(format!("{cmd} {escaped_args}"));
        } else {
            // Interactive shell
            let script_path = if target_shell_path.is_some() {
                // Non-bash: write env script, generate bash wrapper that execs into target shell
                let env_script_path = self.devenv_dotfile.join("shell-env.sh");
                let mut env_content = shell_env;
                // `trim_end()` above strips the trailing newline after
                // `eval "${shellHook:-}"`. Without a separator, the first
                // `export PATH='…'` lands on that same physical line, bash
                // consumes the quotes, and PATH values with spaces word-split.
                push_shell_fragment(&mut env_content, &dotenv_activation);
                push_shell_fragment(&mut env_content, &task_exports);
                push_shell_fragment(&mut env_content, &task_messages);
                push_shell_fragment(&mut env_content, &dotenv_messages);
                push_shell_fragment(&mut env_content, crate::shell_env::CD_INTO_SHELL_CWD);
                std::fs::write(&env_script_path, &env_content)
                    .into_diagnostic()
                    .wrap_err("Failed to write env script")?;

                let env_diff_helpers = dialect.env_diff_helpers();
                let target_path_str = target_shell_path.as_deref().unwrap();
                let shell_keybindings = devenv_shell::keybindings::ShellKeybindings::default();

                let rcfile_ctx = RcfileContext {
                    env_script_path: &env_script_path,
                    env_diff_helpers,
                    reload_hook: "",
                    target_shell_path: Some(target_path_str),
                    init_dir: &self.devenv_dotfile,
                    shell_keybindings: &shell_keybindings,
                    prompt_prefix: self.options.shell_settings.prompt_prefix,
                };

                let rcfile_content = dialect.rcfile_content(&rcfile_ctx);
                dialect
                    .write_init_files(&rcfile_ctx)
                    .into_diagnostic()
                    .wrap_err("Failed to write shell init files")?;

                write_executable_script(&self.devenv_dotfile, &rcfile_content)
            } else {
                // Bash (default)
                let mut script = bash_init_script(&shell_env);
                push_shell_fragment(&mut script, &dotenv_activation);
                push_shell_fragment(&mut script, &task_exports);
                push_shell_fragment(&mut script, &task_messages);
                push_shell_fragment(&mut script, &dotenv_messages);
                push_shell_fragment(&mut script, crate::shell_env::CD_INTO_SHELL_CWD);
                if self.options.shell_settings.prompt_prefix {
                    script.push_str(BashDialect.prompt_prefix());
                    script.push('\n');
                }
                write_executable_script(&self.devenv_dotfile, &script)
            };

            let interactive_args = dialect.interactive_args();
            shell_cmd.args(&interactive_args.prefix);
            shell_cmd.arg(&script_path);
            shell_cmd.args(&interactive_args.suffix);
        }

        // Use target shell path for SHELL env var when available
        let shell_for_env = target_shell_path.as_deref().unwrap_or(&bash);
        crate::shell_env::apply_shell_env(
            &mut shell_cmd,
            shell_for_env,
            &self.options.shell_settings.clean,
            self.shell_cwd.as_deref(),
        );

        // Inject OTEL trace context so instrumented subprocesses join the trace.
        devenv_activity::inject_trace_propagation_env(|key, value| {
            shell_cmd.env(key, value);
        });

        Ok(shell_cmd)
    }

    /// Prepare to launch an interactive shell.
    /// Returns a ShellCommand that should be executed after cleanup.
    pub async fn shell(&self) -> Result<ShellCommand> {
        self.prepare_exec(None, &[]).await
    }

    /// Prepare a command for exec.
    ///
    /// This method accepts `Option<String>` for the command to support both:
    /// - Interactive shell: `prepare_exec(None, &[])`
    /// - Command execution: `prepare_exec(Some(cmd), args)`
    ///
    /// Returns a ShellCommand containing the prepared command.
    /// The caller is responsible for executing it at the appropriate time
    /// (after TUI cleanup, terminal restore, etc.).
    pub async fn prepare_exec(&self, cmd: Option<String>, args: &[String]) -> Result<ShellCommand> {
        let shell_cmd = self.prepare_shell(&cmd, args).await?;
        Ok(ShellCommand {
            command: shell_cmd.into_std(),
        })
    }

    /// Run a command and return the output, streaming stdout/stderr to the TUI.
    ///
    /// This method accepts `String` (not `Option<String>`) because it's specifically
    /// designed for running commands and capturing their output. Unlike `exec_in_shell`,
    /// this method always requires a command and spawns the process to stream output
    /// line by line to the TUI activity.
    pub async fn run_in_shell(
        &self,
        cmd: String,
        args: &[String],
        activity_name: Option<&str>,
    ) -> Result<Output> {
        let mut shell_cmd = self.prepare_shell(&Some(cmd), args).await?;
        shell_cmd.stdout(Stdio::piped());
        shell_cmd.stderr(Stdio::piped());

        let activity = activity!(INFO, operation, activity_name.unwrap_or("Running in shell"));

        let mut child = shell_cmd.spawn().into_diagnostic()?;

        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");

        let mut stdout_reader = BufReader::new(stdout);
        let mut stderr_reader = BufReader::new(stderr);

        let mut stdout_bytes: Vec<u8> = Vec::new();
        let mut stderr_bytes: Vec<u8> = Vec::new();
        let mut stdout_closed = false;
        let mut stderr_closed = false;
        let mut stdout_line_buf: Vec<u8> = Vec::new();
        let mut stderr_line_buf: Vec<u8> = Vec::new();

        loop {
            if stdout_closed && stderr_closed {
                break;
            }

            tokio::select! {
                result = stdout_reader.read_until(b'\n', &mut stdout_line_buf), if !stdout_closed => {
                    match result {
                        Ok(0) => stdout_closed = true,
                        Ok(_) => {
                            let line = String::from_utf8_lossy(&stdout_line_buf);
                            let line = line.trim_end_matches('\n');
                            activity.log(line);
                            stdout_bytes.extend_from_slice(&stdout_line_buf);
                            stdout_line_buf.clear();
                        }
                        Err(e) => {
                            activity.error(format!("Error reading stdout: {e}"));
                            stdout_closed = true;
                        }
                    }
                }
                result = stderr_reader.read_until(b'\n', &mut stderr_line_buf), if !stderr_closed => {
                    match result {
                        Ok(0) => stderr_closed = true,
                        Ok(_) => {
                            let line = String::from_utf8_lossy(&stderr_line_buf);
                            let line = line.trim_end_matches('\n');
                            activity.error(line);
                            stderr_bytes.extend_from_slice(&stderr_line_buf);
                            stderr_line_buf.clear();
                        }
                        Err(e) => {
                            activity.error(format!("Error reading stderr: {e}"));
                            stderr_closed = true;
                        }
                    }
                }
            }
        }

        let status = child.wait().await.into_diagnostic()?;

        if !status.success() {
            activity.fail();
        }

        Ok(Output {
            status,
            stdout: stdout_bytes,
            stderr: stderr_bytes,
        })
    }

    pub async fn update(&self, input_name: &Option<String>) -> Result<Option<String>> {
        let lock_file = self.config.paths.lock_file.display();
        let msg = match input_name {
            Some(input_name) => format!("Updating {lock_file} with input {input_name}"),
            None => format!("Updating {lock_file}"),
        };

        let activity = activity!(INFO, operation, &msg);
        let cnix = self.require_cnix()?;
        async {
            cnix.update(
                input_name,
                &self.options.inputs,
                &self.options.input_overrides.override_inputs,
            )
            .await
        }
        .in_activity(&activity)
        .await?;

        self.show_new_changelogs().await
    }

    /// Display changes after a project update has completed resolution.
    pub async fn show_new_changelogs(&self) -> Result<Option<String>> {
        let changelog = crate::changelog::Changelog::new(&self.backend, &self.paths());
        match changelog.show_new().await {
            Ok(output) => Ok(output),
            Err(e) => {
                warn!("Failed to show changelogs: {}", e);
                Ok(None)
            }
        }
    }

    pub async fn prepare_repl(&self) -> Result<()> {
        self.setup_cachix().await?;
        self.require_cnix()?.prepare_repl().await
    }

    pub async fn launch_repl(&self) -> Result<()> {
        self.setup_cachix().await?;
        self.require_cnix()?.launch_repl().await
    }

    pub async fn has_processes(&self) -> Result<bool> {
        let value = self
            .has_processes
            .get_or_try_init(|| async {
                let processes = self
                    .backend
                    .eval_devenv(&["devenv.config.processes"])
                    .await?;
                Ok::<bool, miette::Report>(processes.trim() != "{}")
            })
            .await?;
        Ok(*value)
    }

    #[instrument_activity("Loading tasks")]
    async fn load_tasks(&self) -> Result<Vec<tasks::TaskConfig>> {
        let tasks_json_file = {
            let gc_root = self.devenv_dot_gc.join("task-config");
            self.backend
                .build_devenv(
                    &["devenv.config.task.config"],
                    BuildOptions {
                        gc_root: Some(gc_root),
                    },
                )
                .await?
        };
        let tasks_json_file: Vec<PathBuf> = tasks_json_file.into_iter().map(|p| p.0).collect();
        // parse tasks config
        let tasks_json = fs::read_to_string(&tasks_json_file[0])
            .await
            .map_err(|e| miette::miette!("Failed to read task config file: {}", e))?;
        let tasks: Vec<tasks::TaskConfig> = serde_json::from_str(&tasks_json)
            .map_err(|e| miette::miette!("Failed to parse task config: {}", e))?;

        // Cache task names for shell completions
        let task_names: Vec<&str> = tasks.iter().map(|t| t.name.as_str()).collect();
        let cache_path = self.devenv_dotfile.join("task-names.txt");
        if let Err(e) = fs::write(&cache_path, task_names.join("\n")).await {
            debug!("Failed to write task name cache for completions: {}", e);
        }

        Ok(tasks)
    }

    /// Run tasks and return their outputs as JSON string.
    #[allow(clippy::too_many_arguments)]
    pub async fn tasks_run(
        &self,
        roots: Vec<String>,
        run_mode: devenv_tasks::RunMode,
        show_output: bool,
        cli_inputs: Vec<String>,
        input_json: Option<String>,
        verbosity: VerbosityLevel,
        strict_ports: bool,
    ) -> Result<String> {
        if roots.is_empty() {
            bail!("No tasks specified.");
        }
        let cli_input = parse_cli_task_inputs(&cli_inputs, input_json.as_deref())?;

        // Nix serializes every process into tasks.json, even for an unrelated
        // task. Leave allocation disabled so only the scheduler can claim ports.
        self.load_running_ports(true).await;
        self.setup_cachix().await?;
        let owner = self.task_run_process_owner().await?;
        let schedule = async || -> Result<Tasks> {
            let mut tasks = self.load_tasks().await?;
            for task in &mut tasks {
                task.show_output |= show_output;
                if !cli_input.is_empty()
                    && roots.iter().any(|root| {
                        task.name == *root || task.name.starts_with(&format!("{root}:"))
                    })
                {
                    merge_task_input(task, &cli_input)?;
                }
            }

            let config = self
                .make_task_config(roots.clone(), tasks, run_mode, HashMap::new())
                .await?;
            debug!(
                event = devenv_activity::SerdeValuable(&config).as_tracing_value(),
                "Loaded task config"
            );
            let mut builder = Tasks::builder(config, verbosity, Arc::clone(&self.shutdown))
                .with_refresh_task_cache(self.options.cache_settings.refresh_task_cache);
            if let Some(owner) = &owner {
                builder = builder.with_process_owner(Arc::clone(owner));
            }
            Ok(builder.build().await?)
        };

        let mut tasks = schedule().await?;
        // Keep reservations separate from the evaluator. It must only read
        // fixed assignments, never allocate for processes outside the schedule.
        let reservations = PortAllocator::new();
        reservations.set_enabled(true);
        reservations.set_strict(strict_ports);
        let mut ports = tasks.scheduled_process_ports().await;
        let mut changed = false;
        for (process, name, port) in &mut ports {
            let allocated = reservations
                .allocate(process, name, *port)
                .map_err(|error| miette!("{error}"))?;
            changed |= allocated != *port;
            *port = allocated;
        }
        if changed {
            // Commands, probes and the shell can embed the port. Only a moved
            // port requires another evaluation, keyed by these assignments.
            self.port_allocator.seed(&ports);
            self.require_cnix()?.invalidate_eval_state()?;
            tasks = schedule().await?;
            if tasks.scheduled_process_ports().await != ports {
                bail!(
                    "Task dependencies changed during port allocation. Keep process selection independent of allocated port values."
                );
            }
        }
        tasks.set_environment(self.capture_shell_environment().await?);
        tasks.set_port_reservations(reservations.take_reservations());

        // Stop processes started as task dependencies. Without this they are
        // orphaned: devenv spawns every process into its own session, so they
        // survive the CLI's exit and are reparented to init. Processes owned
        // by a running manager are never registered with this runner, so the
        // stop leaves them running.
        let (status, outputs) = run_tasks(tasks, true).await?;

        if status.has_failures() {
            miette::bail!("Some tasks failed");
        }

        Ok(serde_json::to_string(&outputs).expect("parsing of outputs failed"))
    }

    pub async fn tasks_list(&self, json: bool) -> Result<String> {
        let tasks = self.load_tasks().await?;

        if json {
            return format_tasks_json(&tasks);
        }

        if tasks.is_empty() {
            return Ok("No tasks defined.".to_string());
        }

        Ok(format_tasks_tree(&tasks))
    }

    /// Run enterShell tasks and return env vars exported by tasks (e.g., PATH with venv/bin).
    /// Task failures are logged as warnings but don't prevent shell entry.
    ///
    /// If `pre_captured_envs` is provided (e.g. from test() which already captured envs),
    /// those are used directly; otherwise a fresh capture is performed.
    pub async fn run_enter_shell_tasks(
        &self,
        pre_captured_envs: Option<HashMap<String, String>>,
        verbosity: VerbosityLevel,
    ) -> Result<(BTreeMap<String, String>, Vec<String>)> {
        let envs = match pre_captured_envs {
            Some(e) => e,
            None => self.capture_shell_environment().await?,
        };

        let task_configs = self.load_tasks().await?;
        // Shell entry proceeds even if some tasks fail (matches interactive reload behavior).
        let (_status, exports, messages) = self
            .run_tasks_with_roots(
                vec!["devenv:enterShell".to_string()],
                task_configs,
                envs,
                verbosity,
            )
            .await?;
        Ok((exports, messages))
    }

    /// Run tasks with the given roots, storing exports on self for prepare_shell().
    async fn run_tasks_with_roots(
        &self,
        roots: Vec<String>,
        task_configs: Vec<tasks::TaskConfig>,
        envs: HashMap<String, String>,
        verbosity: VerbosityLevel,
    ) -> Result<(tasks::TasksStatus, BTreeMap<String, String>, Vec<String>)> {
        // Evaluation extensions record the external inputs used to build this
        // shell. Only task changes to those inputs require a fresh EvalState.
        let eval_inputs = self.eval_inputs.snapshot_inputs();
        let bash = self.get_bash_path().await?;
        let config = tasks::Config {
            roots,
            tasks: task_configs,
            run_mode: devenv_tasks::RunMode::All,
            runtime_dir: self.devenv_runtime.clone(),
            cache_dir: self.devenv_state_dir(),
            sudo_context: None,
            env: envs,
            bash,
            ignore_process_deps: false,
            exit_on_idle: Some(false),
            supervisor: devenv_processes::SupervisionMode::Native,
            capability_broker: None,
        };

        let tasks = Tasks::builder(config, verbosity, Arc::clone(&self.shutdown))
            .build()
            .await?;

        let (status, outputs) = run_tasks(tasks, true).await?;

        let exports = outputs.collect_env_exports();
        let messages = outputs.collect_messages();
        // Store on self so prepare_shell() can inject them into the bash script.
        // Clone for return value, move originals into Mutex.
        let ret = (status, exports.clone(), messages.clone());
        *self.task_exports.lock().unwrap() = exports;
        *self.task_messages.lock().unwrap() = messages;
        // Shell configuration is captured before these tasks execute. Rebuild
        // it only when a task changed an observed eval input.
        if self
            .eval_inputs
            .inputs_changed(&eval_inputs)
            .into_diagnostic()?
        {
            self.refresh_dev_environment().await?;
        }
        Ok(ret)
    }

    /// Get the path to bash.
    pub async fn get_bash_path(&self) -> Result<String> {
        let gc_root = self.devenv_dotfile.join("bash");
        let path = match self.backend.get_bash(&gc_root, false).await {
            Ok(p) => p,
            Err(e) => {
                trace!("Failed to get bash: {}. Rebuilding.", e);
                self.backend.get_bash(&gc_root, true).await?
            }
        };
        Ok(path.to_string_lossy().into_owned())
    }

    /// Check whether a string is a valid POSIX environment variable name
    /// (`[a-zA-Z_][a-zA-Z0-9_]*`). Used to filter bash internal entries like
    /// `BASH_FUNC_my_func%%` that would produce invalid `export` statements.
    fn is_valid_env_name(name: &str) -> bool {
        let mut chars = name.chars();
        match chars.next() {
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
            _ => return false,
        }
        chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    }

    fn parse_env_null_separated(content: &[u8]) -> Vec<(String, String)> {
        let mut envs = Vec::new();
        for entry in content.split(|&b| b == 0) {
            if entry.is_empty() {
                continue;
            }
            let entry_str = String::from_utf8_lossy(entry);
            let mut parts = entry_str.splitn(2, '=');
            if let (Some(key), Some(value)) = (parts.next(), parts.next()) {
                envs.push((key.to_string(), value.to_string()));
            }
        }
        envs
    }

    #[instrument(skip(self))]
    async fn capture_shell_environment(&self) -> Result<HashMap<String, String>> {
        let temp_dir = tempfile::TempDir::with_prefix("devenv-env")
            .into_diagnostic()
            .wrap_err("Failed to create temporary directory for environment capture")?;

        let script_path = temp_dir.path().join("script");
        let env_path = temp_dir.path().join("env");

        // Pass the output path as an argument so a TMPDIR containing spaces or
        // shell metacharacters is never interpolated into shell source.
        let script = r#"env -0 > "$1""#;
        fs::write(&script_path, script)
            .await
            .into_diagnostic()
            .wrap_err_with(|| format!("Failed to write script to {}", script_path.display()))?;
        fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .await
            .into_diagnostic()
            .wrap_err_with(|| {
                format!(
                    "Failed to set execute permissions on {}",
                    script_path.display()
                )
            })?;

        // Run script and capture the Nix shell environment variables.
        // Skip the legacy shellHook task runner (devenv-tasks run devenv:enterShell)
        // because the 2.0+ Rust code runs enterShell tasks separately via
        // run_enter_shell_tasks(). Running them inside this subprocess would
        // be redundant and, worse, a @completed task failure there would cause the
        // subprocess to exit non-zero, aborting the environment capture.
        let env_path_arg = env_path.to_string_lossy().into_owned();
        let mut cmd = self
            .prepare_shell_with_script_dir(
                &Some(shell_escape::escape(script_path.to_string_lossy()).into_owned()),
                &[env_path_arg],
                temp_dir.path(),
            )
            .await?;
        cmd.env("DEVENV_SKIP_TASKS", "1");
        let subprocess_span = debug_span!(
            target: "devenv_activity::spans",
            "shell_capture_subprocess",
            otel.name = "capturing shell environment subprocess",
            devenv.activity.kind = "command",
            devenv.shell.stage = "capture_environment",
            devenv.command = %cmd.as_std().get_program().to_string_lossy(),
            devenv.command.exit_code = tracing::field::Empty,
            devenv.command.stdout_bytes = tracing::field::Empty,
            devenv.command.stderr_bytes = tracing::field::Empty,
            devenv.outcome = tracing::field::Empty,
            otel.status_code = tracing::field::Empty
        );
        let output_result = async {
            cmd.output()
                .await
                .into_diagnostic()
                .wrap_err("Failed to execute environment capture script")
        }
        .instrument(subprocess_span.clone())
        .await;

        match &output_result {
            Ok(output) => {
                if let Some(exit_code) = output.status.code() {
                    subprocess_span.record("devenv.command.exit_code", exit_code as i64);
                }
                subprocess_span.record("devenv.command.stdout_bytes", output.stdout.len());
                subprocess_span.record("devenv.command.stderr_bytes", output.stderr.len());
                if output.status.success() {
                    subprocess_span.record("devenv.outcome", "success");
                } else {
                    subprocess_span.record("devenv.outcome", "failed");
                    subprocess_span.record("otel.status_code", "ERROR");
                }
            }
            Err(_) => {
                subprocess_span.record("devenv.outcome", "failed");
                subprocess_span.record("otel.status_code", "ERROR");
            }
        }
        let output = output_result?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            miette::bail!("Shell environment capture failed: {}", stderr);
        }

        // Parse the null-separated environment variables (env -0 output).
        // Using null separators correctly handles multiline values such as
        // BASH_FUNC_* entries, which would be truncated by line-based parsing.
        let content = fs::read(&env_path)
            .await
            .into_diagnostic()
            .wrap_err_with(|| {
                format!("Failed to read environment file at {}", env_path.display())
            })?;
        let shell_envs = Self::parse_env_null_separated(&content);

        let mut envs: HashMap<String, String> = self.options.shell_settings.clean.kept_env_vars();

        for (key, value) in shell_envs {
            if Self::is_valid_env_name(&key) {
                envs.insert(key, value);
            }
        }

        Ok(envs)
    }

    /// Build the dev environment, cache it, and capture shell env vars.
    async fn configure_shell(&self) -> Result<HashMap<String, String>> {
        let phase1 = devenv_activity::start!(Activity::operation("Configuring shell").parent(None));
        async {
            let dev_env = self.get_dev_environment_inner(false).await?;
            self.cache_dev_environment(dev_env);
            self.capture_shell_environment().await
        }
        .in_activity(&phase1)
        .await
    }

    pub async fn test(&self, verbosity: VerbosityLevel, strict_ports: bool) -> Result<()> {
        self.prepare_process_ports(strict_ports).await;
        self.setup_cachix().await?;

        // ── Phase 1: Configuring shell ──────────────────────────────
        let envs = self.configure_shell().await?;
        let has_processes = self.has_processes().await?;

        // ── Phase 2: Running enterTest tasks ─────────────────────────
        // Run all tasks rooted at devenv:enterTest, which includes enterShell
        // tasks (e.g., devenv:python:virtualenv) as dependencies. This runs
        // git-hooks:run and other enterTest tasks in a single pass.
        // Exports are stored on self so prepare_shell() injects them.
        let mut envs = envs;
        {
            let task_configs = self.load_tasks().await?;
            let (status, exports, _messages) = self
                .run_tasks_with_roots(
                    vec!["devenv:enterTest".to_string()],
                    task_configs,
                    envs.clone(),
                    verbosity,
                )
                .await?;
            if status.has_failures() {
                bail!("enterTest tasks failed");
            }
            envs.extend(exports);
        }

        // ── Phase 3: Building tests ─────────────────────────────────
        let test_script = {
            let phase3 =
                devenv_activity::start!(Activity::operation("Building tests").parent(None));
            async {
                let gc_root = self.devenv_dot_gc.join("test");
                let test_script = self
                    .backend()
                    .build_devenv(
                        &["devenv.config.test"],
                        BuildOptions {
                            gc_root: Some(gc_root),
                        },
                    )
                    .await?;
                Ok::<String, miette::Report>(
                    shell_escape::escape(test_script[0].as_path().to_string_lossy()).into_owned(),
                )
            }
            .in_activity(&phase3)
            .await?
        };

        // ── Phase 4: Starting processes (if needed) ─────────────────
        if has_processes {
            let options = ProcessOptions {
                mode: ClientRunMode::ReturnAfterStart,
                ..Default::default()
            };
            self.start_processes(
                vec![],
                devenv_tasks::RunMode::All,
                envs,
                options,
                None,
                &mut ProcessStartOwnership::Unclaimed,
            )
            .await?;
        }

        // ── Phase 5: Running tests ──────────────────────────────────
        // prepare_shell will use cached dev_env, avoiding redundant activity wrapping.
        // Don't propagate errors yet so that Phase 6 always runs
        // and detached processes don't become orphans on test failure.
        let result = self
            .run_in_shell(test_script, &[], Some("Running tests"))
            .await;

        // ── Phase 6: Stopping processes ─────────────────────────────
        let test_processes = match self.native_api_server.get() {
            Some(server) => server.manager().tasks().test_processes().await,
            None => Default::default(),
        };
        if has_processes {
            self.down().await?;
        }

        // Now propagate any error from run_in_shell.
        let result = result?;

        if !result.status.success() {
            message(ActivityLevel::Error, "Tests failed :(");
            bail!("Tests failed");
        }

        // A process can fail after startup while the test script succeeds.
        // stop_all preserves terminal failures, including exhausted retries.
        if let Some(server) = self.native_api_server.get() {
            let status = server.manager().tasks().get_completion_status().await;
            if test_processes.has_failures() || status.has_failures() {
                bail!("A process failed during devenv test");
            }
        }

        message(ActivityLevel::Info, "Tests passed :)");
        Ok(())
    }

    pub async fn metadata(&self) -> Result<crate::metadata::Metadata> {
        self.setup_cachix().await?;
        let json = self.backend.eval_devenv(&["config.infoSections"]).await?;
        let info_sections = serde_json::from_str(&json)
            .into_diagnostic()
            .wrap_err("Failed to parse config.infoSections")?;
        let inputs = crate::metadata::load_inputs(&self.config.paths.lock_file)?;
        Ok(crate::metadata::Metadata {
            inputs,
            info_sections,
        })
    }

    pub async fn build(&self, attributes: &[String]) -> Result<Vec<(String, PathBuf)>> {
        self.setup_cachix().await?;
        let activity = activity!(INFO, operation, "Building");
        async move {
            fn flatten_object(prefix: &str, value: &serde_json::Value) -> Vec<String> {
                match value {
                    // Null values indicate unevaluable/missing attributes - skip them
                    serde_json::Value::Null => vec![],
                    // String values are store paths - these are buildable leaves
                    serde_json::Value::String(_) => {
                        vec![prefix.to_string()]
                    }
                    serde_json::Value::Object(obj) => {
                        // If this object has outPath, it's a derivation - treat as leaf
                        if obj.contains_key("outPath") {
                            vec![prefix.to_string()]
                        } else {
                            // Recurse into nested objects
                            obj.iter()
                                .flat_map(|(k, v)| flatten_object(&format!("{prefix}.{k}"), v))
                                .collect()
                        }
                    }
                    // Other values (numbers, bools, arrays) shouldn't appear but skip them
                    _ => vec![],
                }
            }

            let attributes: Vec<String> = if attributes.is_empty() {
                let build_output = self.backend.eval_devenv(&["build"]).await?;
                serde_json::from_str::<serde_json::Value>(&build_output)
                    .map_err(|e| miette::miette!("Failed to parse build output: {}", e))?
                    .as_object()
                    .ok_or_else(|| miette::miette!("Build output is not an object"))?
                    .iter()
                    .flat_map(|(key, value)| flatten_object(key, value))
                    .collect()
            } else {
                let mut flattened = Vec::new();
                for attr in attributes {
                    let path = format!("build.{attr}");
                    let eval_result = self.backend.eval_devenv(&[path.as_str()]).await;
                    match eval_result {
                        Ok(eval_output) => {
                            let value: serde_json::Value = serde_json::from_str(&eval_output)
                                .map_err(|e| {
                                    miette::miette!(
                                        "Failed to parse eval output for {}: {}",
                                        attr,
                                        e
                                    )
                                })?;
                            let flat = flatten_object(attr, &value);
                            flattened.extend(flat);
                        }
                        Err(_) => {
                            flattened.push(attr.to_string());
                        }
                    }
                }
                flattened
            };

            let full_attrs: Vec<String> = attributes
                .iter()
                .map(|a| format!("devenv.config.{a}"))
                .collect();
            let attr_refs: Vec<&str> = full_attrs.iter().map(AsRef::as_ref).collect();
            let outputs = self
                .backend
                .build_devenv(&attr_refs, BuildOptions::default())
                .await?;
            let paths: Vec<PathBuf> = outputs.into_iter().map(|p| p.0).collect();

            Ok(attributes.into_iter().zip(paths).collect())
        }
        .in_activity(&activity)
        .await
    }

    pub async fn eval(&self, attributes: &[String]) -> Result<String> {
        self.setup_cachix().await?;
        let activity = activity!(INFO, operation, "Evaluating");
        async move {
            let mut results = serde_json::Map::new();

            for attr in attributes {
                let full_attr = format!("devenv.config.{attr}");
                let eval_output = self.backend.eval_devenv(&[full_attr.as_str()]).await?;
                let value: serde_json::Value = serde_json::from_str(&eval_output).map_err(|e| {
                    miette::miette!("Failed to parse eval output for {}: {}", attr, e)
                })?;
                results.insert(attr.clone(), value);
            }

            let json = serde_json::to_string_pretty(&results)
                .map_err(|e| miette::miette!("Failed to serialize JSON: {}", e))?;

            Ok(json)
        }
        .in_activity(&activity)
        .await
    }

    pub async fn up(
        &self,
        processes: Vec<String>,
        task_mode: devenv_tasks::RunMode,
        options: ProcessOptions,
        verbosity: VerbosityLevel,
    ) -> Result<ProcessStartOutcome> {
        self.prepare_process_ports(options.strict_ports).await;
        self.setup_cachix().await?;

        // ── Phase 1: Configuring shell ──────────────────────────────
        let mut envs = self.configure_shell().await?;

        if !self.has_processes().await? {
            message(
                ActivityLevel::Error,
                "No 'processes' option defined: https://devenv.sh/processes/",
            );
            bail!("No processes defined");
        }

        // ── Phase 2: Loading and running enterShell tasks ─────────────
        let mut task_configs = self.load_tasks().await?;
        let (_status, exports, _messages) = self
            .run_tasks_with_roots(
                vec!["devenv:enterShell".to_string()],
                task_configs.clone(),
                envs.clone(),
                verbosity,
            )
            .await?;
        envs.extend(exports);

        // When enabled, named process ports become friendly localhost URLs.
        // The proxy is shared across projects and starts lazily on the first
        // `devenv up` that has at least one route.
        self.reconcile_proxy_routes(
            &mut task_configs,
            &envs,
            options.frontend_command_tx.as_ref(),
        )
        .await?;

        // ── Phase 3: Running processes ──────────────────────────────
        let mut ownership = ProcessStartOwnership::Unclaimed;
        let result = self
            .start_processes(
                processes,
                task_mode,
                envs,
                options,
                Some(task_configs),
                &mut ownership,
            )
            .await;
        if should_clear_proxy_routes(ownership, result.is_err()) {
            crate::proxy::clear(&self.proxy_owner());
        }
        result
    }

    /// Say which launched processes run on a port other than the declared one.
    async fn report_moved_ports(task_configs: &[tasks::TaskConfig], parent: &Activity) {
        async {
            for line in moved_port_lines(task_configs) {
                message(ActivityLevel::Info, line);
            }
        }
        .in_activity(parent)
        .await;
    }

    /// Start processes after shell environment and tasks are already configured.
    async fn start_processes(
        &self,
        processes: Vec<String>,
        task_mode: devenv_tasks::RunMode,
        envs: HashMap<String, String>,
        mut options: ProcessOptions,
        preloaded_tasks: Option<Vec<tasks::TaskConfig>>,
        ownership: &mut ProcessStartOwnership,
    ) -> Result<ProcessStartOutcome> {
        let phase4 = devenv_activity::start!(Activity::operation("Running processes").parent(None));
        let manager_descriptor = async {
            let implementation_json = self
                .backend
                .eval_devenv(&["devenv.config.process.manager.implementation"])
                .await?;
            let implementation = serde_json::from_str::<String>(&implementation_json)
                .unwrap_or_else(|_| implementation_json.trim().trim_matches('"').to_string());

            // Capability declarations were added after devenv 2.2. A newer
            // CLI may still be paired with older Nix modules, so absence of
            // this attribute selects the Rust compatibility declaration for
            // managers known to this binary.
            let declared_capabilities = match self
                .backend
                .eval_devenv(&["devenv.config.process.manager.capabilities"])
                .await
            {
                Ok(json) => Some(
                    serde_json::from_str::<processes::ManagerCapabilities>(&json).map_err(
                        |error| {
                            miette!(
                                "Invalid capability declaration for process manager '{}': {}",
                                implementation,
                                error
                            )
                        },
                    )?,
                ),
                Err(error) => {
                    debug!(
                        manager = %implementation,
                        %error,
                        "process-manager capabilities unavailable; using Rust compatibility data"
                    );
                    None
                }
            };

            // Adapter settings describe how the CLI implements the declared
            // outcomes. Keep their compatibility fallback separate from the
            // capabilities: a launch requirement or stop mechanism is not a
            // user-visible operation in its own right.
            let declared_adapter = match self
                .backend
                .eval_devenv(&["devenv.config.process.manager.adapter"])
                .await
            {
                Ok(json) => Some(
                    serde_json::from_str::<processes::ManagerAdapter>(&json).map_err(
                        |error| {
                            miette!(
                                "Invalid adapter declaration for process manager '{}': {}",
                                implementation,
                                error
                            )
                        },
                    )?,
                ),
                Err(error) => {
                    debug!(
                        manager = %implementation,
                        %error,
                        "process-manager adapter settings unavailable; using Rust compatibility data"
                    );
                    None
                }
            };
            Ok::<_, miette::Report>(processes::ManagerDescriptor::resolve(
                implementation,
                declared_capabilities,
                declared_adapter,
            ))
        }
        .in_activity(&phase4)
        .await?;

        // A self-daemonizing manager would leave our process scope and lose
        // its secret files. Treat configured detachment like `up -d`, but
        // leave `devenv test` in charge of its own lease and shutdown.
        if !manager_descriptor.is_native() && options.mode == ClientRunMode::Follow {
            let detach = self.backend.eval_devenv(&["processManagerDetach"]).await?;
            if serde_json::from_str::<bool>(&detach).into_diagnostic()? {
                options.mode = ClientRunMode::ReturnAfterStart;
                options.daemon = true;
                options.log_to_file = true;
            }
        }

        if options.mode == ClientRunMode::ReturnAfterStart {
            manager_descriptor.require(processes::ManagerOperation::BackgroundStart)?;
        }
        if !processes.is_empty() {
            manager_descriptor.require(processes::ManagerOperation::ColdStartSubset)?;
        }

        match (
            manager_descriptor.is_native(),
            manager_descriptor.adapter.client,
        ) {
            (true, processes::ManagerClient::NativeApi)
            | (false, processes::ManagerClient::None) => {}
            (true, processes::ManagerClient::None) => {
                bail!("the native process manager requires the native API client adapter")
            }
            (false, processes::ManagerClient::NativeApi) => bail!(
                "external process manager '{}' cannot use the native API client adapter",
                manager_descriptor.id
            ),
        }

        // Create appropriate manager based on implementation
        if manager_descriptor.is_native() {
            info!("Using native process manager with task-based dependency ordering");

            let mut task_configs = match preloaded_tasks {
                Some(t) => t,
                None => self.load_tasks().await?,
            };
            // Decide once which processes this `up` launches (and force-enable
            // explicitly named ones); the resolved set feeds the cold start,
            // the daemon config, and the attach paths alike.
            let launch_names = Self::resolve_launch_processes(&mut task_configs, &processes)?;
            let roots = Self::process_roots_for_launch(&task_configs, &processes);

            if roots.is_empty() {
                bail!("No process tasks found to run");
            }

            trace!(
                "Running {} process tasks with dependency ordering: {:?}",
                roots.len(),
                roots
            );

            // Authenticate for every declared capability-bearing process while
            // the caller still has a terminal. The manager may start disabled
            // processes later, after it has detached.
            let capability_requests = capability_requests(&task_configs);
            let capabilities_required_now = capabilities_required_now(&task_configs);

            let config = self
                .make_task_config(roots, task_configs, task_mode, envs)
                .await?;

            // Serialize discovery and publication across foreground and detached
            // cold starts. Release before following a manager or waiting for readiness.
            let startup_lock = self.lock_native_startup().await?;
            let pid_file = self.native_manager_pid_file();
            let pid_status = processes::check_pid_file(&pid_file).await;
            let manager_running = matches!(&pid_status, Ok(processes::PidStatus::Running(_)));
            *ownership = if manager_running {
                ProcessStartOwnership::Existing
            } else if options.mode == ClientRunMode::Follow && !options.daemon {
                ProcessStartOwnership::Foreground
            } else {
                ProcessStartOwnership::Detached
            };

            if manager_running {
                // Attaching hands launch decisions to the existing manager.
                drop(self.port_allocator.take_reservations());
            } else {
                Self::report_moved_ports(&config.tasks, &phase4).await;
            }
            if options.daemon {
                // Spawn a separate daemon process via re-exec to avoid
                // fork-safety issues in this multithreaded process.
                return self
                    .spawn_daemon_processes(
                        config,
                        manager_running,
                        &launch_names,
                        &capability_requests,
                        capabilities_required_now,
                        options.frontend_command_tx.as_ref(),
                    )
                    .await;
            }

            // If a manager is already running (e.g. started by `devenv up -d`),
            // attach to it over the control socket and start the up-enabled
            // processes instead of starting a second manager (which would
            // clobber the daemon's PID file/socket and orphan it).
            if let Ok(processes::PidStatus::Running(pid)) = pid_status {
                drop(startup_lock);
                // Detached callers must not take ownership of another manager,
                // and unattended callers must not enter a long-running attach.
                let interactivity = if std::env::var_os("CI").is_none()
                    && !is_ai_agent()
                    && std::io::stderr().is_foreground_terminal()
                {
                    ClientInteractivity::Interactive
                } else {
                    ClientInteractivity::NonInteractive
                };
                if !should_attach_to_running_manager(options.mode, interactivity) {
                    bail!(
                        "Processes already running with PID {}. Stop them first with: devenv processes down",
                        pid
                    );
                }

                manager_descriptor.require(processes::ManagerOperation::DevenvAttach)?;
                self.attach_start_up_processes(&launch_names).await?;
                info!(names = ?launch_names, "attached to running process manager");
                self.run_attached_view(
                    &phase4,
                    options.frontend_event_rx.take(),
                    options.frontend_command_tx.take(),
                )
                .await?;
                return Ok(ProcessStartOutcome::Completed);
            }

            let mut tasks_runner =
                tasks::Tasks::builder(config, VerbosityLevel::Normal, self.shutdown.clone())
                    .build()
                    .await
                    .map_err(|e| miette!("Failed to build task runner: {}", e))?;

            if options.mode == ClientRunMode::ReturnAfterStart {
                let blockers = tasks_runner.disabled_process_dependencies().await;
                if !blockers.is_empty() {
                    let details = blockers
                        .iter()
                        .map(|(dependent, dependency)| {
                            format!("'{dependent}' waits for '{dependency}' (start.enable = false)")
                        })
                        .collect::<Vec<_>>()
                        .join("; ");
                    bail!(
                        "Process dependencies cannot start: {details}. Enable the dependency or make the dependency edge conditional."
                    );
                }
            }

            if let Some(broker) = processes::start_capability_broker(
                &capability_requests,
                capabilities_required_now,
                self.process_runtime_dir()?,
                options.frontend_command_tx.as_ref(),
                std::process::Stdio::inherit(),
            )
            .await?
            {
                tasks_runner
                    .set_capability_broker(&broker)
                    .wrap_err("Failed to connect capability broker")?;
            }

            tasks_runner.set_port_reservations(self.port_allocator.take_reservations());
            let tasks_runner = Arc::new(tasks_runner);

            // The persistent manager owns the task execution scope. That scope
            // owns the one process runner used by all of its process tasks.
            let manager = Arc::new(tasks::NativeProcessManager::new(
                Arc::clone(&tasks_runner),
                processes::ManagerResidence::InProcess,
            ));

            // Start command processing before task execution so that
            // Ctrl-R works even while tasks are still running (e.g. when
            // a process task is waiting on an auto start off dependency).
            if let Some(rx) = options.frontend_event_rx.take() {
                manager.start_command_listener(rx);
            }

            // Run process tasks under the Phase 4 activity.
            // Auto start off processes (start.enable = false) are handled by the
            // process manager: they appear in the TUI as stopped.
            trace!("devenv.up: running process tasks");
            let (scheduled_tx, scheduled_rx) = tokio::sync::oneshot::channel();
            let initial_tasks = {
                let tasks_runner = Arc::clone(&tasks_runner);
                tokio::spawn(async move {
                    tasks_runner
                        .run_with_parent_activity_and_signal_scheduled(
                            Arc::new(phase4),
                            scheduled_tx,
                        )
                        .await
                })
            };

            // Publish the manager once the process graph is scheduled, as the
            // daemon does, so that another `devenv up` sees it while processes
            // are still starting instead of starting a second manager.
            let published = async {
                scheduled_rx.await.into_diagnostic().wrap_err(
                    "Initial process scheduling stopped before the manager was available",
                )?;
                let api_server = tasks::NativeApiServer::start(manager)?;
                processes::write_pid(&api_server.manager().manager_pid_file(), std::process::id())
                    .await
                    .map_err(|e| miette!("Failed to write manager PID: {}", e))?;
                Ok::<_, miette::Report>(api_server)
            }
            .await;
            let api_server = match published {
                Ok(server) => {
                    drop(startup_lock);
                    server
                }
                Err(error) => {
                    // Setup tasks and dependency waiters use the command's shutdown
                    // token, separately from the process supervisors stopped below.
                    self.shutdown.shutdown();
                    let _ = tasks_runner.process_runner().stop_all().await;
                    // Keep the lock until failed startup has finished cleaning up.
                    let _ = initial_tasks.await;
                    return Err(error);
                }
            };

            let _outputs = initial_tasks.await;
            let task_status = tasks_runner.get_completion_status().await;
            trace!("devenv.up: process tasks completed");

            let pid_file = api_server.manager().manager_pid_file();

            if task_status.has_failures() {
                // A caller such as `devenv test` must not leave successfully
                // started process siblings behind when another task fails.
                let _ = tasks_runner.process_runner().stop_all().await;
                let _ = tokio::fs::remove_file(&pid_file).await;
                bail!("Process tasks failed");
            }

            if options.mode == ClientRunMode::Follow {
                trace!(
                    "devenv.up: calling run_event_loop (native manager, following client), global_token_cancelled={}",
                    self.shutdown.is_cancelled()
                );
                let result = api_server
                    .manager()
                    .run_event_loop(
                        self.shutdown.cancellation_token(),
                        None,
                        processes::OnIdle::Linger,
                    )
                    .await
                    .map_err(|e| miette!("Process manager error: {}", e));
                trace!("devenv.up: run_event_loop returned");

                let _ = tokio::fs::remove_file(&pid_file).await;
                drop(api_server);
                result?;
            } else {
                self.native_api_server.set(api_server).map_err(|_| {
                    miette!("an in-process native manager is already running for this command")
                })?;
            }

            return Ok(ProcessStartOutcome::Completed);
        }

        // External managers retain their existing lifecycle. Native ownership
        // is assigned only after taking the startup lock and checking discovery.
        *ownership = if self.external_process_manager_state_exists() {
            ProcessStartOwnership::Existing
        } else if options.mode == ClientRunMode::Follow && !options.daemon {
            ProcessStartOwnership::Foreground
        } else {
            ProcessStartOwnership::Detached
        };
        // A manager that is already running keeps its own ports.
        if !matches!(*ownership, ProcessStartOwnership::Existing)
            && let Some(mut task_configs) = preloaded_tasks
            && Self::resolve_launch_processes(&mut task_configs, &processes).is_ok()
        {
            Self::report_moved_ports(&task_configs, &phase4).await;
        }
        let launcher_script = async {
            let gc_root = self.devenv_dot_gc.join("procfilescript");
            let paths = self
                .backend()
                .build_devenv(
                    &["devenv.config.procfileScript"],
                    BuildOptions {
                        gc_root: Some(gc_root),
                    },
                )
                .await?;
            Ok::<PathBuf, miette::Report>(paths[0].as_path().to_path_buf())
        }
        .in_activity(&phase4)
        .await?;

        let stop_command =
            if manager_descriptor.adapter.stop == processes::ManagerStopMethod::Command {
                let build = async {
                    let gc_root = self.devenv_dot_gc.join("process-manager-shutdown");
                    self.backend()
                        .build_devenv(
                            &["devenv.config.process.manager.stopCommand"],
                            BuildOptions {
                                gc_root: Some(gc_root),
                            },
                        )
                        .await
                }
                .in_activity(&phase4)
                .await;
                match build {
                    Ok(paths) => paths.first().map(|path| path.as_path().to_path_buf()),
                    Err(error) => {
                        // Modules predating adapter declarations still have the
                        // durable process scope as a safe fallback.
                        debug!(
                            manager = %manager_descriptor.id,
                            %error,
                            "command stop adapter unavailable; using process-scope cleanup"
                        );
                        None
                    }
                }
            } else {
                None
            };

        let manager = processes::ExternalManager::new(
            manager_descriptor,
            launcher_script,
            stop_command,
            self.devenv_dotfile.clone(),
            self.process_runtime_dir()?.clone(),
        );

        // Pre-initialize the task cache so the per-process `devenv-tasks`
        // invocations that the process manager spawns concurrently don't race to
        // create and migrate the same SQLite database (#2897). After this the
        // database already exists in WAL mode with migrations applied, so the
        // children only open it for reads at startup. Best-effort: on failure we
        // fall back to the previous behaviour.
        if let Err(e) = devenv_tasks::warm_cache(&self.devenv_dotfile).await {
            warn!(error = %e, "failed to pre-initialize task cache");
        }

        // External managers handle their own per-process startup.
        drop(self.port_allocator.take_reservations());
        if options.mode == ClientRunMode::ReturnAfterStart {
            let start_request = processes::BackgroundStartRequest {
                processes,
                log_to_file: options.log_to_file,
                env: envs,
            };
            manager
                .start_background_with(start_request, |scope| {
                    // `devenv test` still needs the files after a short-lived manager exits.
                    if !options.daemon {
                        return Ok(());
                    }
                    self.secret_files.handoff_to_scope(scope).wrap_err(
                        "Failed to hand off SecretSpec files to the detached process manager",
                    )
                })
                .await?;
            Ok(ProcessStartOutcome::Completed)
        } else {
            let command = manager.prepare_follow_command(&processes, &envs).await?;
            Ok(ProcessStartOutcome::Exec(ShellCommand { command }))
        }
    }

    /// Reserve native manager discovery until startup publishes or finishes cleanup.
    async fn lock_native_startup(&self) -> Result<nix::fcntl::Flock<std::fs::File>> {
        use nix::fcntl::{Flock, FlockArg};

        let runtime_dir = self.process_runtime_dir()?;
        std::fs::create_dir_all(runtime_dir)
            .into_diagnostic()
            .wrap_err("Failed to create process runtime directory")?;
        let lock_path = runtime_dir.join("native-start.lock");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .into_diagnostic()
            .wrap_err_with(|| format!("Failed to open startup lock {}", lock_path.display()))?;
        let mut waiting = false;
        let cancel = self.shutdown.cancellation_token();
        loop {
            if self.shutdown.is_cancelled() {
                bail!("Process manager startup cancelled");
            }
            match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
                Ok(lock) => return Ok(lock),
                Err((returned_file, nix::errno::Errno::EWOULDBLOCK)) => {
                    file = returned_file;
                    if !waiting {
                        debug!(path = %lock_path.display(), "Waiting for native process manager startup lock");
                        waiting = true;
                    }
                }
                Err((_, error)) => {
                    bail!(
                        "Failed to acquire startup lock {}: {}",
                        lock_path.display(),
                        error
                    );
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => bail!("Process manager startup cancelled"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
            }
        }
    }

    /// Spawn a daemon process that runs the native process manager.
    ///
    /// Instead of fork (which is unsafe in multithreaded programs), this
    /// re-execs the current binary with a hidden `daemon-processes` subcommand.
    /// The launch socket transfers port reservations before authorizing startup.
    /// The caller holds the startup lock until the daemon publishes its PID.
    async fn spawn_daemon_processes(
        &self,
        mut config: tasks::Config,
        manager_running: bool,
        launch_names: &[String],
        capability_requests: &[processes::CapabilityRequest],
        capabilities_required_now: bool,
        frontend_command_tx: Option<&tokio::sync::mpsc::Sender<FrontendCommand>>,
    ) -> Result<ProcessStartOutcome> {
        let pid_file = self.native_manager_pid_file();

        // If a manager is already running, attach to it and start the requested
        // processes rather than spawning a second daemon.
        if manager_running {
            // A foreground `devenv up` invocation in another terminal owns its
            // processes: scheduling into it from here would silently mutate a
            // view the user is watching, and its exit would tear the
            // processes down anyway. The running manager answers its own
            // residence over the control socket, so an in-process manager is
            // always detected. `None` (an older daemon that predates the mode
            // request) is treated as a daemon and attached, preserving the
            // previous behavior.
            if matches!(
                processes::NativeManagerClient::query_manager_residence(&self.native_socket_path())
                    .await,
                Some(processes::ManagerResidence::InProcess)
            ) {
                bail!(
                    "Processes are already owned by a foreground `devenv up`. Attach with plain `devenv up`, or stop them first with `devenv processes down`"
                );
            }
            self.attach_start_up_processes(launch_names).await?;
            info!(names = ?launch_names, "attached to running process manager");
            return Ok(ProcessStartOutcome::Completed);
        }

        let runtime_dir = self.process_runtime_dir()?;
        let log_file_path = runtime_dir.join("daemon.log");

        // The broker outlives this invocation, so its diagnostics go to the
        // daemon log rather than to a terminal that may already be gone.
        let broker_log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_file_path)
            .map_err(|e| miette!("Failed to create daemon log: {}", e))?;
        config.capability_broker = processes::start_capability_broker(
            capability_requests,
            capabilities_required_now,
            runtime_dir,
            frontend_command_tx,
            std::process::Stdio::from(broker_log),
        )
        .await?;

        // Serialize the task config for the daemon
        let config_file = runtime_dir.join("daemon-config.json");
        let config_json = serde_json::to_string(&config)
            .map_err(|e| miette!("Failed to serialize task config: {}", e))?;
        tokio::fs::write(&config_file, &config_json)
            .await
            .into_diagnostic()
            .wrap_err("Failed to write daemon config")?;

        let devenv_exe = std::env::current_exe()
            .map_err(|e| miette!("Failed to get current executable: {}", e))?;

        let log_file = std::fs::File::create(&log_file_path)
            .map_err(|e| miette!("Failed to create daemon log: {}", e))?;

        let (launch, daemon) = std::os::unix::net::UnixStream::pair().into_diagnostic()?;
        let mut cmd = std::process::Command::new(&devenv_exe);
        cmd.arg("daemon-processes")
            .arg(&config_file)
            .current_dir(&self.devenv_root)
            .stdin(std::os::fd::OwnedFd::from(daemon))
            .stdout(std::process::Stdio::null())
            .stderr(log_file);

        // Put the daemon in its own process group so terminal signals
        // (Ctrl-C / SIGHUP) don't reach it. The parent exits quickly,
        // so the daemon is reparented to PID 1.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| miette!("Failed to spawn daemon: {}", e))?;
        // Close the parent copy of the receiving endpoint so daemon exit
        // interrupts the sender even for a large set of reservations.
        drop(cmd);
        let started = self
            .secret_files
            .handoff_to(Some(child.id()))
            .and_then(|()| {
                self.port_allocator
                    .take_reservations()
                    .send_to_daemon(&launch)
                    .into_diagnostic()
                    .wrap_err("Failed to authorize daemon startup")
            });
        drop(launch);
        if let Err(error) = started {
            // Closing the socket aborts startup before the daemon schedules tasks.
            let _ = child.wait();
            return Err(error);
        }
        wait_for_daemon_pid(
            &mut child,
            &pid_file,
            &log_file_path,
            std::time::Duration::from_secs(120),
        )
        .await?;

        let pid = std::fs::read_to_string(&pid_file)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        info!("Processes starting in background (PID: {})", pid);
        info!("Wait with: devenv processes wait");
        info!("Stop with: devenv processes down");

        Ok(ProcessStartOutcome::Completed)
    }

    pub async fn down(&self) -> Result<()> {
        if let Some(server) = self.native_api_server.get() {
            server.manager().stop_all().await?;
            crate::proxy::clear(&self.proxy_owner());
            return Ok(());
        }

        // Determine which manager is running and create appropriate instance
        let manager: Box<dyn processes::ProcessManagerControl> =
            if self.native_manager_pid_file().exists() {
                // Native process manager is running — use a path-only client,
                // not a process runner pointed at the daemon's state directory.
                let runtime_dir = self.process_runtime_dir()?.clone();
                Box::new(processes::NativeManagerClient::new(runtime_dir))
            } else if self.external_process_manager_state_exists() {
                // A detached external process manager is running.
                // Stopping does not invoke the launcher, so a dummy path is sufficient.
                Box::new(self.external_process_manager_control())
            } else {
                crate::proxy::clear(&self.proxy_owner());
                bail!("No process manager is running. Start processes first with `devenv up -d`")
            };

        manager.stop().await?;
        crate::proxy::clear(&self.proxy_owner());
        Ok(())
    }

    pub async fn wait_for_ready(&self, timeout: std::time::Duration) -> Result<()> {
        if self.native_manager_pid_file().exists() {
            processes::ManagerDescriptor::resolve("native", None, None)
                .require(processes::ManagerOperation::WaitReady)?;
            let socket_path = self.native_socket_path();
            let pid_file = self.native_manager_pid_file();
            let start = std::time::Instant::now();
            loop {
                match processes::NativeManagerClient::wait_for_ready(&socket_path).await {
                    Ok(()) => return Ok(()),
                    Err(_) if start.elapsed() < timeout => {
                        // Check that the daemon is still alive before retrying
                        if !matches!(
                            processes::check_pid_file(&pid_file).await,
                            Ok(processes::PidStatus::Running(_))
                        ) {
                            bail!("Process manager exited unexpectedly");
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                    Err(_) => {
                        bail!("Timed out waiting for processes to be ready");
                    }
                }
            }
        } else if self.external_process_manager_state_exists() {
            let adapter = self
                .external_process_manager_control()
                .require_operation(processes::ManagerOperation::WaitReady)
                .await?;
            Self::unsupported_external_client_operation(
                adapter,
                processes::ManagerOperation::WaitReady,
            )
        } else {
            bail!("No process manager is running. Start processes first with `devenv up -d`")
        }
    }

    /// Compute the native process manager socket path.
    fn native_socket_path(&self) -> std::path::PathBuf {
        processes::native_socket_path(&self.devenv_dotfile)
    }

    /// Bail with upgrade guidance when the daemon predates this request type.
    /// "unknown variant" covers requests the old daemon has no arm for;
    /// "missing field" covers a reshaped variant it knows under the same tag
    /// (e.g. the old single-name `start` receiving the new `names` list).
    fn bail_if_stale_daemon(message: &str) -> Result<()> {
        if Self::is_stale_daemon_protocol_error(message) {
            bail!(
                "the running process manager was started by an older devenv; \
                 restart it with `devenv processes down` then `devenv up -d`"
            );
        }
        Ok(())
    }

    fn is_stale_daemon_protocol_error(message: &str) -> bool {
        message.contains("unknown variant") || message.contains("missing field")
    }

    /// One-shot request with a failure-bound timeout; a wedged daemon (accepts
    /// connections but never replies) must not hang the attached client. Not
    /// for `Wait`, which blocks legitimately.
    async fn native_api_request_timeout(
        &self,
        request: &processes::ApiRequest,
        timeout: std::time::Duration,
    ) -> Result<processes::ApiResponse> {
        tokio::time::timeout(timeout, self.native_api_request(request))
            .await
            .map_err(|_| miette!("process manager did not respond in time"))?
    }

    /// One-shot request whose reply takes as long as the work it triggers
    /// (the daemon answers `Start` only after the full task DAG and process
    /// launches complete): bound only the connect/send phase, callers race
    /// the unbounded reply against Ctrl-C.
    async fn native_api_request_bounded_connect(
        &self,
        request: &processes::ApiRequest,
        connect_timeout: std::time::Duration,
    ) -> Result<processes::ApiResponse> {
        let socket_path = self.require_native_manager()?;
        processes::NativeManagerClient::api_request_bounded_connect(
            &socket_path,
            request,
            connect_timeout,
        )
        .await
    }

    /// Send an API request to the running native process manager and return the response.
    async fn native_api_request(
        &self,
        request: &processes::ApiRequest,
    ) -> Result<processes::ApiResponse> {
        let socket_path = self.require_native_manager()?;
        processes::NativeManagerClient::api_request(&socket_path, request).await
    }

    /// Resolve the native manager socket, failing when no native manager runs.
    fn require_native_manager(&self) -> Result<std::path::PathBuf> {
        if self.native_manager_pid_file().exists() {
            Ok(self.native_socket_path())
        } else if self.external_process_manager_state_exists() {
            bail!("This subcommand is only supported with the native process manager")
        } else {
            bail!("No process manager is running. Start processes first with `devenv up -d`")
        }
    }

    /// Check an operation against the contract of the manager that is
    /// actually running. External managers persist this contract at launch,
    /// so later commands do not accidentally consult changed project config.
    async fn require_running_manager_operation(
        &self,
        operation: processes::ManagerOperation,
    ) -> Result<()> {
        if self.native_manager_pid_file().exists() {
            return processes::ManagerDescriptor::resolve("native", None, None).require(operation);
        }
        if self.external_process_manager_state_exists() {
            let adapter = self
                .external_process_manager_control()
                .require_operation(operation)
                .await?;
            return Self::unsupported_external_client_operation(adapter, operation);
        }
        bail!("No process manager is running. Start processes first with `devenv up -d`")
    }

    fn unsupported_external_client_operation(
        adapter: processes::ManagerAdapter,
        operation: processes::ManagerOperation,
    ) -> Result<()> {
        match adapter.client {
            processes::ManagerClient::None => bail!(
                "the running manager declares support for {}, but has no client adapter",
                operation.description()
            ),
            processes::ManagerClient::NativeApi => bail!(
                "the running external manager cannot use the native API client adapter for {}",
                operation.description()
            ),
        }
    }

    pub async fn processes_list(&self) -> Result<String> {
        match self
            .native_api_request(&processes::ApiRequest::List)
            .await?
        {
            processes::ApiResponse::ProcessList { processes } => {
                Ok(format_process_list(&processes))
            }
            processes::ApiResponse::Error { message } => bail!("{}", message),
            other => bail!("Unexpected response: {:?}", other),
        }
    }

    pub async fn processes_status(&self, name: &str) -> Result<String> {
        match self
            .native_api_request(&processes::ApiRequest::Status {
                name: name.to_string(),
            })
            .await?
        {
            processes::ApiResponse::ProcessDetail { info } => Ok(format!(
                "Name:           {}\nPhase:          {}\nRestart count:  {}\n",
                info.name, info.phase, info.restart_count
            )),
            processes::ApiResponse::Error { message } => bail!("{}", message),
            other => bail!("Unexpected response: {:?}", other),
        }
    }

    pub async fn processes_logs(
        &self,
        name: &str,
        lines: usize,
        stdout_only: bool,
        stderr_only: bool,
    ) -> Result<String> {
        match self
            .native_api_request(&processes::ApiRequest::Logs {
                name: name.to_string(),
                lines: Some(lines),
            })
            .await?
        {
            processes::ApiResponse::ProcessLogs { stdout, stderr } => {
                let mut output = String::new();
                if !stderr_only && !stdout.is_empty() {
                    if !stdout_only {
                        output.push_str("==> stdout <==\n");
                    }
                    output.push_str(&stdout);
                    output.push('\n');
                }
                if !stdout_only && !stderr.is_empty() {
                    if !stderr_only {
                        output.push_str("==> stderr <==\n");
                    }
                    output.push_str(&stderr);
                    output.push('\n');
                }
                if output.is_empty() {
                    output.push_str("No logs available.\n");
                }
                Ok(output)
            }
            processes::ApiResponse::Error { message } => bail!("{}", message),
            other => bail!("Unexpected response: {:?}", other),
        }
    }

    async fn expect_ok_response(&self, request: &processes::ApiRequest) -> Result<()> {
        match self.native_api_request(request).await? {
            processes::ApiResponse::Ok => Ok(()),
            processes::ApiResponse::Error { message } => bail!("{}", message),
            other => bail!("Unexpected response: {:?}", other),
        }
    }

    pub async fn processes_restart(&self, name: &str) -> Result<()> {
        self.require_running_manager_operation(processes::ManagerOperation::IndividualControl)
            .await?;
        self.expect_ok_response(&processes::ApiRequest::Restart {
            name: name.to_string(),
        })
        .await
    }

    /// Start one process on the running manager through its scheduler, so
    /// `after`/`before` dependencies are honoured like any other launch. The
    /// reply is truthful: already running is an error (matching the historic
    /// `processes start` strictness), unknown names get config-skew guidance.
    pub async fn processes_start(&self, name: &str) -> Result<()> {
        self.require_running_manager_operation(processes::ManagerOperation::IndividualControl)
            .await?;
        let request = processes::ApiRequest::Start {
            names: vec![name.to_string()],
        };
        match self.native_api_request(&request).await? {
            processes::ApiResponse::Start { outcome } => {
                if outcome.scheduled.contains(&name.to_string()) {
                    return Ok(());
                }
                if outcome.skipped.contains(&name.to_string()) {
                    bail!("Process '{}' is already running or waiting", name);
                }
                if outcome.unknown.contains(&name.to_string()) {
                    bail!(
                        "Process '{}' is not known to the running process manager (it was started with a different configuration). {}",
                        name,
                        RESTART_FOR_CONFIG_GUIDANCE
                    );
                }
                bail!("Failed to start process '{}'", name);
            }
            processes::ApiResponse::Error { message: msg } => {
                Self::bail_if_stale_daemon(&msg)?;
                bail!("{}", msg)
            }
            other => bail!("Unexpected response: {:?}", other),
        }
    }

    pub async fn processes_stop(&self, name: &str) -> Result<()> {
        self.require_running_manager_operation(processes::ManagerOperation::IndividualControl)
            .await?;
        self.expect_ok_response(&processes::ApiRequest::Stop {
            name: name.to_string(),
        })
        .await
    }

    /// Read allocations from a running native manager without enabling new
    /// port allocation for commands that only inspect the environment.
    pub async fn seed_running_ports(&self) {
        self.load_running_ports(false).await;
    }

    /// Configure allocation before the first Nix evaluation (including Cachix
    /// setup), even when there is no manager to supply existing assignments.
    async fn prepare_process_ports(&self, strict_ports: bool) {
        self.port_allocator.set_strict(strict_ports);
        self.port_allocator.set_enabled(true);
        self.load_running_ports(true).await;
    }

    /// Seed manager assignments before Nix evaluation.
    ///
    /// Only seeds from a manager backed by a live PID file. A manager whose PID
    /// file is gone is shutting down (or already dead): its socket can keep
    /// answering for a window after the PID file is removed, and querying it
    /// would seed stale allocations that a fresh `up` must not reuse. Seeding a
    /// stale port made a second project reuse a port a first project already
    /// held, crashing its process with "address already in use". Gating on the
    /// PID file mirrors the liveness signal used by `up()`'s "already running"
    /// guard.
    ///
    /// Best-effort: failures are logged and do not propagate.
    async fn load_running_ports(&self, wait_for_assignments: bool) {
        // A healthy native manager has both a live PID file and an answering
        // socket. If the PID file is not alive, fall back to the generic
        // running-processes check and do not seed from the socket.
        let pid_status = processes::check_pid_file(&self.native_manager_pid_file()).await;
        if !native_manager_seedable(pid_status.as_ref().ok()) {
            self.port_allocator
                .set_allow_in_use(self.processes_running().await);
            return;
        }

        self.port_allocator.set_allow_in_use(false);

        let socket_path = self.native_socket_path();
        let request = processes::NativeManagerClient::api_request(
            &socket_path,
            &processes::ApiRequest::Ports,
        );
        let response = if wait_for_assignments {
            // Allocating without the manager's assignments would hand out
            // ports that differ from the running processes, so wait for them.
            request.await
        } else {
            // Reading runs before every CLI command. A socket that accepts but
            // never answers must not leave those commands waiting indefinitely.
            match tokio::time::timeout(std::time::Duration::from_secs(2), request).await {
                Ok(response) => response,
                Err(_) => {
                    warn!("timed out querying native manager for ports, using base ports");
                    return;
                }
            }
        };

        match response {
            Ok(processes::ApiResponse::PortAllocations { ports }) => {
                let seeds: Vec<(String, String, u16)> = ports
                    .into_iter()
                    .map(|p| (p.process_name, p.port_name, p.port))
                    .collect();
                if !seeds.is_empty() {
                    trace!(
                        count = seeds.len(),
                        "Seeded port allocator from native manager"
                    );
                    self.port_allocator.seed(&seeds);
                }
            }
            Ok(_) => {
                trace!("Unexpected response from native manager ports query");
            }
            Err(e) => {
                trace!("Could not query native manager for ports: {}", e);
            }
        }
    }

    pub fn secretspec_redactor(&self) -> Option<secretspec::Redactor> {
        self.secretspec_redactor.clone()
    }

    pub fn secretspec(&self) -> Option<&ResolvedSecrets> {
        self.secretspec.get()
    }

    /// Inner implementation without activity wrapper.
    /// Called directly by `up()` (which creates its own "Configuring shell" activity)
    /// and by `get_dev_environment()` (which wraps with `#[activity]`).
    async fn get_dev_environment_inner(&self, json: bool) -> Result<DevEnv> {
        self.setup_cachix().await?;
        let gc_root = self.devenv_dot_gc.join("shell");
        let span = debug_span!("evaluating_dev_env");
        let cnix = self.require_cnix()?;
        let env = cnix.dev_env(json, &gc_root).instrument(span).await?;

        // Save timestamped GC root symlink for history tracking and GC protection
        // This is backend-independent: all backends create a gc_root symlink,
        // and we want to track the history of shell environments.
        if let Ok(resolved_gc_root) = fs::canonicalize(&gc_root).await {
            use std::time::{SystemTime, UNIX_EPOCH};
            let now = SystemTime::now();
            let duration = now
                .duration_since(UNIX_EPOCH)
                .expect("System time before UNIX epoch");
            let secs = duration.as_secs();
            let nanos = duration.subsec_nanos();
            let timestamp = format!("{secs}.{nanos}");
            let target = format!("{timestamp}-shell");

            let home_gc_target = self.devenv_home_gc.join(&target);

            // Create timestamped symlink (devenv's GC protection layer)
            if let Err(e) = async {
                if home_gc_target.exists() {
                    fs::remove_file(&home_gc_target)
                        .await
                        .map_err(|e| miette::miette!("Failed to remove existing symlink: {}", e))?;
                }
                tokio::task::spawn_blocking({
                    let resolved = resolved_gc_root.clone();
                    let target_path = home_gc_target.clone();
                    move || std::os::unix::fs::symlink(&resolved, &target_path)
                })
                .await
                .map_err(|e| miette::miette!("Failed to spawn symlink task: {}", e))?
                .map_err(|e| miette::miette!("Failed to create symlink: {}", e))?;
                Ok::<_, miette::Report>(())
            }
            .await
            {
                message(
                    ActivityLevel::Warn,
                    format!(
                        "Failed to create timestamped GC root symlink: {}. \
                         This may affect GC protection but won't prevent the shell from working.",
                        e
                    ),
                );
            }
        } else {
            message(
                ActivityLevel::Warn,
                format!(
                    "Failed to resolve the GC root path to the Nix store: {}. \
                     Try running devenv again with --refresh-eval-cache.",
                    gc_root.display()
                ),
            );
        }

        let mut input_paths = env.inputs.clone();
        input_paths.extend(self.dotenv_watch_paths().await?);
        input_paths.extend(self.process_manager_watch_paths());
        input_paths.sort();
        input_paths.dedup();

        util::write_file_with_lock(
            self.devenv_dotfile.join("input-paths.txt"),
            input_paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .await?;

        // Reload swaps the Devenv instance while already-running commands can
        // still hold paths from its old environment. Successful environments
        // retain those files until the owning process exits.
        self.secret_files.retain_for_current_process()?;
        Ok(DevEnv {
            output: env.bash_env,
        })
    }

    /// Get dev environment with "Configuring shell" activity wrapper.
    /// Used by non-up callers (shell, print-dev-env).
    #[instrument_activity("Configuring shell")]
    pub async fn get_dev_environment(&self, json: bool) -> Result<DevEnv> {
        self.get_dev_environment_inner(json).await
    }
}

/// One line per enabled process port that differs from its declared port.
fn moved_port_lines(task_configs: &[tasks::TaskConfig]) -> Vec<String> {
    let mut lines = Vec::new();
    for task in task_configs {
        let Some(name) = task.name.strip_prefix(devenv_tasks::PROCESS_TASK_PREFIX) else {
            continue;
        };
        let Some(process) = task.process.as_ref().filter(|p| p.start.enable) else {
            continue;
        };
        for (port, declared) in processes::moved_ports(process) {
            lines.push(format!(
                "Process '{name}' uses port {} for '{port}' instead of the declared {declared}",
                process.ports[&port]
            ));
        }
    }
    lines
}

fn format_process_list(processes: &[processes::ProcessInfo]) -> String {
    if processes.is_empty() {
        return "No processes found.\n".to_string();
    }

    let mut output = String::new();
    for process in processes {
        output.push_str(&format!(
            "{:<30} {:<15} restarts: {}",
            process.name, process.phase, process.restart_count
        ));
        if !process.ports.is_empty() {
            let ports: Vec<String> = process
                .ports
                .iter()
                .map(|binding| match process.moved_ports.get(&binding.name) {
                    Some(declared) => format!("{binding} (declared {declared})"),
                    None => binding.to_string(),
                })
                .collect();
            output.push_str(&format!(" ports: {}", ports.join(", ")));
        }
        output.push('\n');
    }
    output
}

/// Run tasks. All output flows through the activity channel which the
/// TUI or [`crate::console::ConsoleOutput`] consume.
async fn run_tasks(
    tasks: Tasks,
    stop_processes: bool,
) -> Result<(tasks::TasksStatus, tasks::Outputs)> {
    let outputs = tasks.run(false).await;
    if stop_processes {
        let _ = tasks.process_runner().stop_all().await;
    }
    let status = tasks.get_completion_status().await;
    Ok((status, outputs))
}

/// Format a set of key-value pairs as shell export statements.
pub fn format_shell_exports(exports: &BTreeMap<String, String>) -> String {
    let mut buf = String::new();
    for (key, value) in exports {
        buf.push_str(&format!(
            "export {}={}\n",
            shell_escape::escape(std::borrow::Cow::Borrowed(key)),
            shell_escape::escape(std::borrow::Cow::Borrowed(value))
        ));
    }
    buf
}

/// Append a shell-script fragment, inserting a newline first if `dest` does
/// not already end with one.
///
/// Empty fragments are a no-op so callers with no task exports or messages
/// leave the env script unchanged. Used when concatenating the Nix env script
/// (which `trim_end()` may leave without a trailing newline) with
/// `format_shell_exports` / task messages.
pub fn push_shell_fragment(dest: &mut String, fragment: &str) {
    if fragment.is_empty() {
        return;
    }
    if !dest.is_empty() && !dest.ends_with('\n') {
        dest.push('\n');
    }
    dest.push_str(fragment);
}

/// Generate a bash init script that sources .bashrc and applies the devenv shell environment.
fn bash_init_script(shell_env: &str) -> String {
    indoc::formatdoc! {
        r#"
        if [ -n "$PS1" ] && [ -e $HOME/.bashrc ]; then
            source $HOME/.bashrc;
        fi

        shopt -u expand_aliases
        {}
        shopt -s expand_aliases
        "#,
        shell_env
    }
}

/// Write a shell script to a content-addressed file with executable permissions.
/// Skips the write if the file already exists (same content hash = same file).
fn write_executable_script(dir: &Path, content: &str) -> PathBuf {
    let hash = &compute_string_hash(content)[..16];
    let path = dir.join(format!("shell-{}.sh", hash));
    if !path.exists() {
        std::fs::write(&path, content).expect("Failed to write shell script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("Failed to set permissions");
    }
    path
}

/// Resolve the path to a shell binary.
///
/// If `$SHELL` basename matches the requested shell name, uses `$SHELL`.
/// Otherwise falls back to looking up the shell in `$PATH` via `which`.
pub fn resolve_shell_path(shell_name: &str) -> String {
    // If $SHELL is an absolute path whose basename matches, use it directly
    if let Ok(shell_env) = std::env::var("SHELL") {
        let path = Path::new(&shell_env);
        if path.is_absolute() && path.file_name().and_then(|n| n.to_str()) == Some(shell_name) {
            trace!("resolve_shell_path: using $SHELL={}", shell_env);
            return shell_env;
        }
    }
    // Otherwise resolve via PATH (handles both bare names like "zsh" and mismatches)
    match which::which(shell_name) {
        Ok(p) => {
            let resolved = p.to_string_lossy().to_string();
            trace!("resolve_shell_path: found {} at {}", shell_name, resolved);
            resolved
        }
        Err(_) => {
            warn!(
                "resolve_shell_path: could not find '{}' in PATH, using bare name",
                shell_name
            );
            shell_name.to_string()
        }
    }
}
#[derive(Clone)]
pub struct DevEnv {
    output: Vec<u8>,
}

/// Parse CLI `--input key=value` and `--input-json '{...}'` into a JSON object map.
///
/// The `--input-json` value (if any) is used as the base, then each `--input key=value`
/// is layered on top. Values are parsed as JSON if valid, otherwise treated as strings.
fn parse_cli_task_inputs(
    inputs: &[String],
    input_json: Option<&str>,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let mut map: serde_json::Map<String, serde_json::Value> = if let Some(json_str) = input_json {
        let value: serde_json::Value = serde_json::from_str(json_str)
            .into_diagnostic()
            .wrap_err("--input-json must be valid JSON")?;
        match value {
            serde_json::Value::Object(m) => m,
            _ => bail!("--input-json must be a JSON object"),
        }
    } else {
        serde_json::Map::new()
    };

    for entry in inputs {
        let (key, raw_value) = entry
            .split_once('=')
            .ok_or_else(|| miette!("--input must be KEY=VALUE, got: {entry}"))?;
        if key.is_empty() {
            bail!("--input key must not be empty, got: {entry}");
        }
        let value = match serde_json::from_str::<serde_json::Value>(raw_value) {
            Ok(v) => v,
            Err(_) => serde_json::Value::String(raw_value.to_string()),
        };
        map.insert(key.to_string(), value);
    }

    Ok(map)
}

/// Merge CLI inputs into a task config's `input` field (shallow merge, CLI wins).
fn merge_task_input(
    task: &mut tasks::TaskConfig,
    cli_input: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let existing = task
        .input
        .get_or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));

    match existing {
        serde_json::Value::Object(obj) => {
            for (k, v) in cli_input {
                obj.insert(k.clone(), v.clone());
            }
            Ok(())
        }
        _ => bail!(
            "Task '{}' has a non-object input; cannot merge CLI inputs",
            task.name
        ),
    }
}

fn format_tasks_tree(tasks: &[tasks::TaskConfig]) -> String {
    use console::style;
    use std::fmt::Write;

    let mut output = String::new();

    // Build task config lookup for extra info
    let task_configs: HashMap<&str, &tasks::TaskConfig> =
        tasks.iter().map(|t| (t.name.as_str(), t)).collect();

    // Get hierarchy edges from the shared function
    let edges = tasks::compute_display_hierarchy(tasks);

    // Build parent -> children mapping
    let mut children_map: HashMap<Option<&str>, Vec<&str>> = HashMap::new();
    for (parent, child) in &edges {
        children_map
            .entry(parent.as_deref())
            .or_default()
            .push(child.as_str());
    }

    // Sort children at each level
    for children in children_map.values_mut() {
        children.sort();
    }

    // Track visited tasks to avoid duplicates
    let mut visited = HashSet::new();

    // Recursive function to format a task and its children
    fn format_task(
        output: &mut String,
        task_name: &str,
        children_map: &HashMap<Option<&str>, Vec<&str>>,
        task_configs: &HashMap<&str, &tasks::TaskConfig>,
        visited: &mut HashSet<String>,
        prefix: &str,
        is_last: bool,
    ) {
        if visited.contains(task_name) {
            return;
        }
        visited.insert(task_name.to_string());

        let connector = if is_last { "└── " } else { "├── " };
        let task = task_configs.get(task_name).copied();
        let is_process = matches!(task.map(|t| t.r#type), Some(tasks::TaskType::Process));

        let name = if is_process {
            style(task_name).cyan().bold().to_string()
        } else {
            style(task_name).bold().to_string()
        };
        let _ = write!(output, "{prefix}{connector}{name}");

        if let Some(task) = task {
            if is_process {
                let _ = write!(output, " {}", style("(process)").dim());
            } else if task.command.is_none() {
                let _ = write!(output, " {}", style("(no command)").dim());
            }

            if !task.description.is_empty() {
                let _ = write!(output, " {}", style(&task.description).dim());
            }
        }

        let _ = writeln!(output);

        // Detail lines (status check, watched files) use the same
        // continuation prefix as child tasks so the tree stays aligned.
        let child_prefix = format!("{}{}", prefix, if is_last { "    " } else { "│   " });

        if let Some(task) = task {
            if task.status.is_some() {
                let _ = writeln!(
                    output,
                    "{child_prefix}{}",
                    style("· has status check").dim()
                );
            }

            if !task.exec_if_modified.is_empty() {
                let files = task.exec_if_modified.join(", ");
                let _ = writeln!(
                    output,
                    "{child_prefix}{} {files}",
                    style("· watches:").dim()
                );
            }
        }

        // Get children of this task
        let children = children_map
            .get(&Some(task_name))
            .cloned()
            .unwrap_or_default();

        for (i, child) in children.iter().enumerate() {
            let is_last_child = i == children.len() - 1;
            format_task(
                output,
                child,
                children_map,
                task_configs,
                visited,
                &child_prefix,
                is_last_child,
            );
        }
    }

    // Format root tasks (those with None as parent)
    let roots = children_map.get(&None).cloned().unwrap_or_default();
    for (i, root) in roots.iter().enumerate() {
        let is_last = i == roots.len() - 1;
        format_task(
            &mut output,
            root,
            &children_map,
            &task_configs,
            &mut visited,
            "",
            is_last,
        );
    }

    // Remove trailing newline for consistency with other commands
    output.truncate(output.trim_end().len());
    output
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskListItem<'a> {
    name: &'a str,
    description: &'a str,
    r#type: tasks::TaskType,
    after: &'a [String],
    before: &'a [String],
    wanted_by: Option<&'a [String]>,
    has_exec: bool,
    has_status: bool,
    cwd: Option<&'a str>,
    exec_if_modified: &'a [String],
}

fn format_tasks_json(tasks: &[tasks::TaskConfig]) -> Result<String> {
    let items: Vec<_> = tasks
        .iter()
        .map(|task| TaskListItem {
            name: &task.name,
            description: &task.description,
            r#type: task.r#type,
            after: &task.after,
            before: &task.before,
            wanted_by: task.wanted_by.as_deref(),
            has_exec: task.command.is_some(),
            has_status: task.status.is_some(),
            cwd: task.cwd.as_deref(),
            exec_if_modified: &task.exec_if_modified,
        })
        .collect();

    serde_json::to_string_pretty(&items).into_diagnostic()
}

#[allow(clippy::too_many_arguments)]
fn build_bootstrap_args(
    config: &NixConfig,
    imports: &[String],
    active_profiles: &[String],
    from_external: bool,
    require_version_match: bool,
    is_testing: bool,
    secretspec: Option<&SecretspecData>,
    lock_fingerprint: &str,
) -> Result<BootstrapArgs> {
    let paths = &config.paths;
    let nix = &config.nix;

    let hostname = hostname::get()
        .ok()
        .map(|h| h.to_string_lossy().into_owned());
    let username = whoami::username().ok();

    let dotfile_relative_path = PathBuf::from(format!(
        "./{}",
        paths
            .dotfile
            .file_name()
            .expect("dotfile has filename")
            .to_string_lossy()
    ));

    let cli_options = CliOptionsConfig(parse_cli_options(
        &config.input_overrides.nix_module_options,
    )?);

    let args = NixArgs {
        version: clap::crate_version!(),
        is_development_version: crate::is_development_version(),
        require_version_match,
        system: &nix.system,
        devenv_root: &paths.root,
        devenv_lock: &paths.lock_file,
        skip_local_src: from_external
            || (!config.input_overrides.nix_module_options.is_empty()
                && !paths.root.join("devenv.nix").exists()),
        devenv_dotfile: &paths.dotfile,
        devenv_dotfile_path: &dotfile_relative_path,
        devenv_tmpdir: &paths.tmp,
        devenv_runtime: &paths.runtime,
        devenv_istesting: is_testing,
        devenv_direnvrc_latest_version: *DIRENVRC_VERSION,
        active_profiles,
        cli_options,
        hostname: hostname.as_deref(),
        username: username.as_deref(),
        git_root: paths.git_root.as_deref(),
        secretspec,
        devenv_inputs: &config.inputs,
        devenv_imports: imports,
        impure: nix.impure,
        nixpkgs_config: config.nixpkgs.clone(),
        lock_fingerprint,
        devenv_state: paths.state.as_deref(),
    };

    BootstrapArgs::from_serializable(&args)
}

fn secretspec_data_for_nix(
    resolved: &ResolvedSecrets,
    provider_override: Option<&str>,
    expose_values: bool,
) -> SecretspecData {
    SecretspecData {
        profile: Some(resolved.profile.clone()),
        provider: provider_override.map(str::to_owned),
        secrets: if expose_values {
            resolved.secrets.clone().into_iter().collect()
        } else {
            Default::default()
        },
    }
}

fn project_cachix_auth_token(
    secret_settings: &SecretSettings,
    resolved: &ResolvedSecrets,
) -> Option<String> {
    let setting = secret_settings
        .secretspec
        .as_ref()
        .and_then(|config| config.cachix_auth_token.as_ref());
    let secret_name = match setting {
        Some(CachixAuthToken::Enabled(false)) => return None,
        Some(setting) => setting.secret_name()?,
        None => CACHIX_AUTH_TOKEN_ENV,
    };
    resolved.secrets.get(secret_name).cloned()
}

fn effective_secretspec_profile(
    config: &devenv_core::config::SecretspecConfig,
    global_profile: Option<&str>,
) -> String {
    config
        .profile
        .clone()
        .or_else(|| global_profile.map(str::to_string))
        .unwrap_or_else(|| "default".to_string())
}

/// Read only profile selection, without resolving any bootstrap values on the
/// workstation. SecretSpec 0.21 keeps its global config type private, so this
/// follows the same etcetera config path and parses the selector we need.
fn load_secretspec_global_profile() -> Result<Option<String>> {
    use etcetera::app_strategy::{AppStrategy, AppStrategyArgs, choose_app_strategy};

    #[derive(serde::Deserialize, Default)]
    struct GlobalDefaults {
        profile: Option<String>,
    }

    #[derive(serde::Deserialize)]
    struct GlobalProfileConfig {
        #[serde(default)]
        defaults: GlobalDefaults,
    }

    let strategy = choose_app_strategy(AppStrategyArgs {
        top_level_domain: String::new(),
        author: String::new(),
        app_name: "secretspec".into(),
    })
    .map_err(|error| miette!("Failed to locate SecretSpec global config: {error}"))?;
    let path = strategy.config_dir().join("config.toml");
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(miette!(
                "Failed to read SecretSpec global config {}: {error}",
                path.display()
            ));
        }
    };
    let config: GlobalProfileConfig = toml::from_str(&contents)
        .map_err(|error| miette!("Failed to parse SecretSpec global config: {error}"))?;
    Ok(config.defaults.profile)
}

fn resolve_secretspec_into(
    devenv_root: &Path,
    secret_settings: &SecretSettings,
    cell: &mut OnceCell<ResolvedSecrets>,
    as_paths: &mut HashSet<String>,
    redactor: Option<&mut Option<secretspec::Redactor>>,
    secret_files: &crate::secret_files::SecretFiles,
) -> Result<()> {
    let secretspec_path = devenv_root.join("secretspec.toml");
    if !secretspec_path.exists() {
        return Ok(());
    }

    let secretspec_config_exists = secret_settings.secretspec.is_some();
    let secretspec_enabled = secret_settings
        .secretspec
        .as_ref()
        .map(|c| c.enable)
        .unwrap_or(false);

    if !secretspec_enabled {
        if !secretspec_config_exists {
            message(
                ActivityLevel::Info,
                indoc::formatdoc! {"
                Found secretspec.toml but secretspec integration is not enabled.

                To enable, add to devenv.yaml:
                  secretspec:
                    enable: true

                To disable this message:
                  secretspec:
                    enable: false

                Learn more: https://devenv.sh/integrations/secretspec/
            "},
            );
        }
        return Ok(());
    }

    let (profile, provider) = if let Some(ref secretspec_config) = secret_settings.secretspec {
        (
            secretspec_config.profile.clone(),
            secretspec_config.provider.clone(),
        )
    } else {
        (None, None)
    };

    let mut secrets = secretspec::Secrets::load_from(&secretspec_path)
        .map_err(|e| miette!("Failed to load secretspec configuration: {}", e))?;
    secret_files.configure(&mut secrets);

    if let Some(ref provider_str) = provider {
        secrets.set_provider(provider_str);
    }
    if let Some(ref profile_str) = profile {
        secrets.set_profile(profile_str);
    }

    let validated_secrets = match secrets.validate()? {
        Ok(validated) => validated,
        Err(e) => {
            return Err(SecretsNeedPrompting {
                provider: provider.clone(),
                profile: profile.clone(),
                missing: e.missing_required,
                source: SecretsPromptSource::Project,
            }
            .into());
        }
    };

    if let Some(redactor) = redactor {
        *redactor = Some(validated_secrets.redactor().map_err(|error| {
            miette!(
                help = "Reduce the total size of the resolved secret values, or run `devenv shell --no-reload` to open a shell without PTY redaction.",
                "Cannot configure SecretSpec shell output redaction ({error})"
            )
        })?);
    }

    as_paths.extend(
        validated_secrets
            .resolution
            .iter()
            .filter(|resolution| resolution.as_path)
            .map(|resolution| resolution.name.clone()),
    );

    let resolved_secrets = validated_secrets
        .resolved
        .secrets
        .iter()
        .map(|(key, value)| Ok((key.clone(), secretspec_text(key, value.expose_secret())?)))
        .collect::<Result<HashMap<_, _>>>()?;
    let resolved = validated_secrets.into_resolved(resolved_secrets);

    cell.set(resolved)
        .map_err(|_| miette!("Secretspec resolved already set"))
}

fn resolve_builtin_cachix_auth_token(
    devenv_root: &Path,
    secret_settings: &SecretSettings,
    secret_name: &str,
) -> Result<Option<String>> {
    let mut secrets = load_cachix_secretspec(devenv_root, secret_name)?;
    let provider = secret_settings
        .secretspec
        .as_ref()
        .and_then(|config| config.provider.clone());

    if let Some(provider) = &provider {
        secrets.set_provider(provider);
    }

    let validated = match secrets.validate()? {
        Ok(validated) => validated,
        Err(error) => {
            return Err(SecretsNeedPrompting {
                provider,
                profile: Some(CACHIX_SECRETSPEC_PROFILE.to_string()),
                missing: error.missing_required,
                source: SecretsPromptSource::Cachix {
                    devenv_root: devenv_root.to_path_buf(),
                    secret_name: secret_name.to_string(),
                },
            }
            .into());
        }
    };

    Ok(validated
        .resolved
        .secrets
        .get(secret_name)
        .map(|secret| secretspec_text(secret_name, secret.expose_secret()))
        .transpose()?)
}

fn secretspec_text(name: &str, value: &[u8]) -> Result<String> {
    std::str::from_utf8(value)
        .map(str::to_owned)
        .into_diagnostic()
        .wrap_err_with(|| format!("SecretSpec secret '{name}' is not valid UTF-8"))
}

/// Whether a native process manager with the given PID-file status is healthy
/// enough to seed port allocations from.
///
/// Only a live PID file qualifies. A missing, stale, or unreadable PID file
/// (`None` when the check itself errored) means the manager is shutting down or
/// already gone; its API socket can keep answering for a window after the PID
/// file is removed. Seeding those stale allocations made a second project reuse
/// a port the first still held, crashing its process with "address already in
/// use". See `Devenv::prepare_process_ports`.
fn native_manager_seedable(pid_status: Option<&processes::PidStatus>) -> bool {
    matches!(pid_status, Some(processes::PidStatus::Running(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_autonomous_agents_are_unattended() {
        use detect_coding_agent::AgentKind;

        assert!(is_unattended_agent(Some(AgentKind::Agent)));
        assert!(!is_unattended_agent(Some(AgentKind::Interactive)));
        assert!(!is_unattended_agent(Some(AgentKind::Hybrid)));
        assert!(!is_unattended_agent(None));
    }

    #[test]
    fn a_warp_terminal_prompt_is_not_an_agent() {
        let env = |vars: &[(&str, &str)]| {
            vars.iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect()
        };

        // Hybrid terminal environment like Warp sets TERM_PROGRAM for every shell it starts, agent or human.
        let warp = detect_coding_agent::detect_with_env(env(&[("TERM_PROGRAM", "WarpTerminal")]));
        assert!(!is_unattended_agent(warp.map(|agent| agent.kind)));

        // Agents with a dedicated marker still switch devenv to unattended output.
        let claude_code = detect_coding_agent::detect_with_env(env(&[("CLAUDECODE", "1")]));
        assert!(is_unattended_agent(claude_code.map(|agent| agent.kind)));
    }

    #[test]
    fn identical_attached_process_commands_compare_by_kind_and_target() {
        let restart_alpha = processes::ProcessCommand::Restart("alpha".to_string());
        assert!(same_process_command(
            &restart_alpha,
            &processes::ProcessCommand::Restart("alpha".to_string())
        ));
        assert!(!same_process_command(
            &restart_alpha,
            &processes::ProcessCommand::Stop("alpha".to_string())
        ));
        assert!(!same_process_command(
            &restart_alpha,
            &processes::ProcessCommand::Restart("beta".to_string())
        ));
    }

    #[test]
    fn cachix_netrc_path_is_absolute_for_relative_runtime_dir() {
        let path = cachix_netrc_path(Path::new("relative/runtime"), 123).unwrap();

        assert!(path.is_absolute());
        assert!(path.ends_with("relative/runtime/netrc.123"));
    }

    #[test]
    fn process_list_renders_ports() {
        let output = format_process_list(&[processes::ProcessInfo {
            name: "web".to_string(),
            phase: processes::ProcessPhase::Ready,
            restart_count: 1,
            ports: vec![
                devenv_activity::PortBinding {
                    name: "http".to_string(),
                    port: 8080,
                },
                devenv_activity::PortBinding {
                    name: "metrics".to_string(),
                    port: 9090,
                },
            ],
            moved_ports: BTreeMap::new(),
        }]);

        assert!(output.contains("restarts: 1 ports: http:8080, metrics:9090\n"));
    }

    #[test]
    fn process_list_marks_ports_that_moved() {
        let output = format_process_list(&[processes::ProcessInfo {
            name: "web".to_string(),
            phase: processes::ProcessPhase::Ready,
            restart_count: 0,
            ports: vec![
                devenv_activity::PortBinding {
                    name: "http".to_string(),
                    port: 8081,
                },
                devenv_activity::PortBinding {
                    name: "metrics".to_string(),
                    port: 9090,
                },
            ],
            moved_ports: BTreeMap::from([("http".to_string(), 8080)]),
        }]);

        assert!(output.contains(" ports: http:8081 (declared 8080), metrics:9090\n"));
    }

    #[test]
    fn moved_port_lines_cover_enabled_processes_only() {
        let with_port = |name: &str, enable: bool, declared: u16, allocated: u16| {
            let mut task = process_task(name, enable);
            let process = task.process.as_mut().unwrap();
            process.ports.insert("http".to_string(), allocated);
            process.base_ports.insert("http".to_string(), declared);
            task
        };
        let mut older_modules = process_task("older-modules", true);
        older_modules
            .process
            .as_mut()
            .unwrap()
            .ports
            .insert("http".to_string(), 7001);
        let configs = [
            with_port("web", true, 8080, 8081),
            with_port("api", true, 9000, 9000),
            with_port("off", false, 5432, 5433),
            older_modules,
        ];

        assert_eq!(
            moved_port_lines(&configs),
            ["Process 'web' uses port 8081 for 'http' instead of the declared 8080"]
        );
    }

    #[test]
    fn process_list_omits_empty_ports() {
        let output = format_process_list(&[processes::ProcessInfo {
            name: "worker".to_string(),
            phase: processes::ProcessPhase::Starting,
            restart_count: 0,
            ports: Vec::new(),
            moved_ports: BTreeMap::new(),
        }]);

        assert!(!output.contains("ports:"));
        assert!(output.ends_with("restarts: 0\n"));
    }

    fn process_task(name: &str, enable: bool) -> tasks::TaskConfig {
        tasks::TaskConfig {
            name: format!("{}{}", devenv_tasks::PROCESS_TASK_PREFIX, name),
            process: Some(processes::ProcessConfig {
                start: processes::config::StartConfig { enable },
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn capability_requests_include_disabled_processes_for_later_starts() {
        let mut database = process_task("database", true);
        database
            .process
            .as_mut()
            .unwrap()
            .linux
            .capabilities
            .push("ipc_lock".to_string());
        let mut api = process_task("api", true);
        api.after
            .push("devenv:processes:database@ready".to_string());
        let mut unrelated = process_task("unrelated", false);
        unrelated
            .process
            .as_mut()
            .unwrap()
            .linux
            .capabilities
            .push("net_admin".to_string());

        let requests = capability_requests(&[database, api, unrelated]);

        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].process, "database");
        assert_eq!(requests[0].capabilities, ["ipc_lock"]);
        assert_eq!(requests[1].process, "unrelated");
        assert_eq!(requests[1].capabilities, ["net_admin"]);
    }

    #[test]
    fn capabilities_required_now_ignores_disabled_processes() {
        let mut disabled = process_task("disabled", false);
        disabled
            .process
            .as_mut()
            .unwrap()
            .linux
            .capabilities
            .push("net_bind_service".to_string());
        let plain = process_task("plain", true);
        assert!(!capabilities_required_now(&[
            disabled.clone(),
            plain.clone()
        ]));

        let mut enabled = process_task("enabled", true);
        enabled
            .process
            .as_mut()
            .unwrap()
            .linux
            .capabilities
            .push("net_bind_service".to_string());
        assert!(capabilities_required_now(&[disabled, plain, enabled]));
    }

    #[test]
    fn test_up_enabled_process_names() {
        let configs = vec![
            process_task("alpha", true),
            process_task("beta", false),
            tasks::TaskConfig {
                name: "devenv:not-a-process".to_string(),
                ..Default::default()
            },
        ];
        assert_eq!(
            Devenv::up_enabled_process_names(&configs),
            vec!["alpha".to_string()]
        );
    }

    #[test]
    fn seeds_ports_only_from_a_live_native_manager() {
        use nix::unistd::Pid;
        use processes::PidStatus;

        let live = PidStatus::Running(Pid::from_raw(1));
        assert!(
            native_manager_seedable(Some(&live)),
            "a manager with a live PID file must be seeded from"
        );

        // A manager whose PID file is gone or stale is shutting down: its socket
        // may still answer with stale port allocations, so it must NOT be seeded
        // from. This is the regression guard for the two-repos port collision.
        assert!(
            !native_manager_seedable(Some(&PidStatus::NotFound)),
            "a missing PID file must not seed"
        );
        assert!(
            !native_manager_seedable(Some(&PidStatus::StaleRemoved)),
            "a stale PID file must not seed"
        );
        assert!(
            !native_manager_seedable(None),
            "an errored PID check must not seed"
        );
    }

    #[test]
    fn secretspec_text_rejects_binary_values() {
        let error = secretspec_text("BINARY_SECRET", &[0xff]).expect_err("invalid UTF-8 must fail");
        assert!(error.to_string().contains("BINARY_SECRET"));
    }

    #[test]
    fn built_in_cachix_manifest_requires_no_project_manifest() {
        let root = tempfile::tempdir().expect("create project root");
        let secrets = load_cachix_secretspec(root.path(), CACHIX_AUTH_TOKEN_ENV)
            .expect("load built-in manifest");

        assert!(
            root.path()
                .read_dir()
                .expect("read project root")
                .next()
                .is_none()
        );
        drop(secrets);
    }

    #[test]
    fn built_in_cachix_manifest_rejects_invalid_secret_name() {
        let root = tempfile::tempdir().expect("create project root");
        let error = match load_cachix_secretspec(root.path(), "not-a-valid-name") {
            Ok(_) => panic!("invalid name must fail"),
            Err(error) => error,
        };

        assert!(
            error
                .to_string()
                .contains("Invalid secretspec.cachix_auth_token")
        );
    }

    #[test]
    fn machine_install_can_hide_secretspec_values_from_nix() {
        let resolved = secretspec::Resolved::new(
            HashMap::from([("BOOTSTRAP_KEY".to_string(), "raw-secret-value".to_string())]),
            "env".to_string(),
            "default".to_string(),
        );

        let hidden = secretspec_data_for_nix(&resolved, Some("env"), false);
        assert_eq!(hidden.profile.as_deref(), Some("default"));
        assert_eq!(hidden.provider.as_deref(), Some("env"));
        assert!(hidden.secrets.is_empty());

        let exposed = secretspec_data_for_nix(&resolved, Some("env"), true);
        assert_eq!(
            exposed.secrets.get("BOOTSTRAP_KEY").map(String::as_str),
            Some("raw-secret-value")
        );
    }

    #[test]
    fn unresolved_machine_install_preserves_effective_secretspec_profile() {
        let config = devenv_core::config::SecretspecConfig {
            enable: true,
            ..Default::default()
        };
        assert_eq!(effective_secretspec_profile(&config, None), "default");

        assert_eq!(effective_secretspec_profile(&config, Some("team")), "team");

        let explicit = devenv_core::config::SecretspecConfig {
            profile: Some("production".to_string()),
            ..config
        };
        assert_eq!(
            effective_secretspec_profile(&explicit, Some("team")),
            "production"
        );
    }

    #[test]
    fn local_machine_install_retains_opportunistic_project_cachix_token() {
        let resolved = secretspec::Resolved::new(
            HashMap::from([(
                CACHIX_AUTH_TOKEN_ENV.to_string(),
                "project-token".to_string(),
            )]),
            "env".to_string(),
            "default".to_string(),
        );
        let mut settings = SecretSettings {
            secretspec: Some(devenv_core::config::SecretspecConfig {
                enable: true,
                ..Default::default()
            }),
        };

        assert_eq!(
            project_cachix_auth_token(&settings, &resolved).as_deref(),
            Some("project-token")
        );

        settings.secretspec.as_mut().unwrap().cachix_auth_token =
            Some(CachixAuthToken::Enabled(false));
        assert!(project_cachix_auth_token(&settings, &resolved).is_none());
    }

    #[test]
    fn built_in_cachix_secret_prompts_without_project_manifest() {
        let root = tempfile::tempdir().expect("create project root");
        let settings = SecretSettings {
            secretspec: Some(devenv_core::config::SecretspecConfig {
                enable: true,
                provider: Some("dotenv:.env".to_string()),
                cachix_auth_token: Some(CachixAuthToken::Enabled(true)),
                ..Default::default()
            }),
        };

        let error =
            resolve_builtin_cachix_auth_token(root.path(), &settings, CACHIX_AUTH_TOKEN_ENV)
                .expect_err("missing built-in token must request prompting");
        let prompt = error
            .downcast::<SecretsNeedPrompting>()
            .expect("error should request SecretSpec prompting");

        assert_eq!(prompt.missing, vec![CACHIX_AUTH_TOKEN_ENV]);
        assert!(matches!(prompt.source, SecretsPromptSource::Cachix { .. }));
    }

    #[test]
    fn built_in_cachix_secret_resolves_relative_provider_from_project_root() {
        let root = tempfile::tempdir().expect("create project root");
        std::fs::write(root.path().join(".env"), "CACHIX_AUTH_TOKEN=test-token\n")
            .expect("write dotenv provider");
        let settings = SecretSettings {
            secretspec: Some(devenv_core::config::SecretspecConfig {
                enable: true,
                provider: Some("dotenv:.env".to_string()),
                cachix_auth_token: Some(CachixAuthToken::Enabled(true)),
                ..Default::default()
            }),
        };

        let token =
            resolve_builtin_cachix_auth_token(root.path(), &settings, CACHIX_AUTH_TOKEN_ENV)
                .expect("resolve built-in token");

        assert_eq!(token.as_deref(), Some("test-token"));
    }

    #[test]
    fn secretspec_large_values_only_limit_shell_output_redaction() {
        let root = tempfile::tempdir().unwrap();
        let value = "x".repeat(64 * 1024 + 1);
        std::fs::write(
            root.path().join("secretspec.toml"),
            format!(
                r#"[project]
name = "large-secret-test"
revision = "1.0"
require_reason = false
[profiles.default]
VALUE = {{ description = "large value", default = {value:?} }}
"#
            ),
        )
        .unwrap();
        let settings = SecretSettings {
            secretspec: Some(devenv_core::config::SecretspecConfig {
                enable: true,
                provider: Some("null://".into()),
                ..Default::default()
            }),
        };
        let mut cell = OnceCell::new();
        let mut as_paths = HashSet::new();
        let secret_files = crate::secret_files::SecretFiles::new(Some(std::process::id()));
        resolve_secretspec_into(
            root.path(),
            &settings,
            &mut cell,
            &mut as_paths,
            None,
            &secret_files,
        )
        .expect("ordinary resolution must not impose a redaction limit");
        assert_eq!(cell.get().unwrap().secrets["VALUE"], value);

        let error = resolve_secretspec_into(
            root.path(),
            &settings,
            &mut OnceCell::new(),
            &mut as_paths,
            Some(&mut None),
            &secret_files,
        )
        .unwrap_err();
        assert!(error.to_string().contains("64 KiB"));
        assert!(
            error
                .help()
                .unwrap()
                .to_string()
                .contains("devenv shell --no-reload")
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn project_secretspec_records_and_retains_as_path_values() {
        let root = tempfile::tempdir().expect("create project root");
        std::fs::write(
            root.path().join("secretspec.toml"),
            r#"[project]
name = "machines-test"
revision = "1.0"
require_reason = false

[profiles.default]
BOOTSTRAP_KEY = { description = "bootstrap key", as_path = true }
"#,
        )
        .expect("write SecretSpec manifest");
        std::fs::write(root.path().join(".env"), "BOOTSTRAP_KEY=secret-contents\n")
            .expect("write dotenv provider");
        let settings = SecretSettings {
            secretspec: Some(devenv_core::config::SecretspecConfig {
                enable: true,
                provider: Some("dotenv:.env".to_string()),
                ..Default::default()
            }),
        };
        let mut cell = OnceCell::new();
        let mut as_paths = HashSet::new();

        let mut redactor = None;
        resolve_secretspec_into(
            root.path(),
            &settings,
            &mut cell,
            &mut as_paths,
            Some(&mut redactor),
            &crate::secret_files::SecretFiles::new(Some(std::process::id())),
        )
        .expect("resolve project SecretSpec");
        assert_eq!(redactor.unwrap().redact(b"secret-contents"), b"[REDACTED]");

        assert!(as_paths.contains("BOOTSTRAP_KEY"));
        let path = PathBuf::from(&cell.get().unwrap().secrets["BOOTSTRAP_KEY"]);
        assert_eq!(
            std::fs::read_to_string(path).expect("as_path file remains alive"),
            "secret-contents"
        );
    }

    #[test]
    fn up_enabled_process_names_treats_missing_config_as_enabled() {
        // Regression: a process task with `process: None` defaults to
        // `start.enable = true` (StartConfig::default and
        // build_process_config both treat the missing config as enabled), and
        // `resolve_launch_processes` agrees via `is_none_or`. The default-set
        // helper must too, or a bare `devenv up` attaching to a running
        // manager silently drops such a process from the launch set while a
        // cold start would have launched it.
        let configs = vec![
            process_task("alpha", true),
            tasks::TaskConfig {
                name: format!("{}gamma", devenv_tasks::PROCESS_TASK_PREFIX),
                process: None,
                ..Default::default()
            },
        ];
        assert_eq!(
            Devenv::up_enabled_process_names(&configs),
            vec!["alpha".to_string(), "gamma".to_string()],
            "a process with no explicit `process` config defaults to enabled"
        );
    }

    #[test]
    fn attach_requires_follow_mode_and_an_interactive_client() {
        assert!(should_attach_to_running_manager(
            ClientRunMode::Follow,
            ClientInteractivity::Interactive
        ));

        for (mode, interactivity) in [
            (ClientRunMode::Follow, ClientInteractivity::NonInteractive),
            (
                ClientRunMode::ReturnAfterStart,
                ClientInteractivity::Interactive,
            ),
            (
                ClientRunMode::ReturnAfterStart,
                ClientInteractivity::NonInteractive,
            ),
        ] {
            assert!(
                !should_attach_to_running_manager(mode, interactivity),
                "{mode:?}, {interactivity:?}"
            );
        }
    }

    #[test]
    fn attached_manager_routes_survive_failed_invocations() {
        for ownership in [
            ProcessStartOwnership::Unclaimed,
            ProcessStartOwnership::Existing,
        ] {
            assert!(!should_clear_proxy_routes(ownership, true));
            assert!(!should_clear_proxy_routes(ownership, false));
        }
        assert!(should_clear_proxy_routes(
            ProcessStartOwnership::Detached,
            true
        ));
        assert!(!should_clear_proxy_routes(
            ProcessStartOwnership::Detached,
            false
        ));
        assert!(should_clear_proxy_routes(
            ProcessStartOwnership::Foreground,
            false
        ));
    }

    #[tokio::test]
    async fn daemon_pid_wait_accepts_late_live_child() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("native-manager.pid");
        let log_file = temp.path().join("daemon.log");
        let mut child = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .unwrap();
        let child_pid = child.id();
        let delayed_pid_file = pid_file.clone();
        let publish_pid = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            processes::write_pid(&delayed_pid_file, child_pid)
                .await
                .unwrap();
        });

        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            wait_for_daemon_pid(
                &mut child,
                &pid_file,
                &log_file,
                std::time::Duration::from_millis(10),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        publish_pid.await.unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn daemon_pid_wait_reports_exited_child() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("native-manager.pid");
        let log_file = temp.path().join("daemon.log");
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 7"])
            .spawn()
            .unwrap();

        let error = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            wait_for_daemon_pid(
                &mut child,
                &pid_file,
                &log_file,
                std::time::Duration::from_secs(120),
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.to_string().contains("Daemon exited unexpectedly"));
    }

    #[test]
    fn resolve_launch_processes_defaults_to_up_enabled() {
        let mut configs = vec![process_task("alpha", true), process_task("beta", false)];
        let names = Devenv::resolve_launch_processes(&mut configs, &[]).unwrap();
        assert_eq!(names, vec!["alpha".to_string()]);
        // No names requested: the disabled process stays disabled.
        assert!(!configs[1].process.as_ref().unwrap().start.enable);
    }

    #[test]
    fn resolve_launch_processes_force_enables_explicit_names() {
        let mut configs = vec![
            process_task("alpha", true),
            process_task("beta", false),
            tasks::TaskConfig {
                name: format!("{}gamma", devenv_tasks::PROCESS_TASK_PREFIX),
                process: None,
                ..Default::default()
            },
        ];
        let names = Devenv::resolve_launch_processes(
            &mut configs,
            &["beta".to_string(), "gamma".to_string()],
        )
        .unwrap();
        assert_eq!(names, vec!["beta".to_string(), "gamma".to_string()]);
        // Explicitly requested processes are force-enabled, including a
        // missing process config (None) which is materialized as enabled.
        assert!(configs[1].process.as_ref().unwrap().start.enable);
        assert!(configs[2].process.as_ref().unwrap().start.enable);
        // Unrequested processes outside the dependency closure are parked if
        // they enter the scheduled graph later, but explicit subset roots do
        // not schedule them merely because they exist.
        assert!(!configs[0].process.as_ref().unwrap().start.enable);
    }

    #[test]
    fn process_roots_for_launch_keeps_bare_up_full_set() {
        let configs = vec![
            process_task("alpha", true),
            process_task("beta", false),
            tasks::TaskConfig {
                name: "devenv:not-a-process".to_string(),
                ..Default::default()
            },
        ];
        assert_eq!(
            Devenv::process_roots_for_launch(&configs, &[]),
            vec![
                format!("{}alpha", devenv_tasks::PROCESS_TASK_PREFIX),
                format!("{}beta", devenv_tasks::PROCESS_TASK_PREFIX),
            ],
            "bare up keeps all process roots so disabled processes register as not-started"
        );
    }

    #[test]
    fn process_roots_for_launch_limits_explicit_subset_roots() {
        let mut configs = vec![
            process_task("alpha", true),
            process_task("beta", true),
            process_task("gamma", true),
        ];
        configs[1].after = vec![format!("{}gamma", devenv_tasks::PROCESS_TASK_PREFIX)];

        let requested = vec!["beta".to_string()];
        let launch_names = Devenv::resolve_launch_processes(&mut configs, &requested).unwrap();

        assert_eq!(
            launch_names,
            vec!["beta".to_string()],
            "resolved launch names remain the user-requested roots"
        );
        assert_eq!(
            Devenv::process_roots_for_launch(&configs, &requested),
            vec![format!("{}beta", devenv_tasks::PROCESS_TASK_PREFIX)],
            "RunMode::Before will pull beta's prerequisites without making alpha a root"
        );
    }

    #[test]
    fn resolve_launch_processes_enables_dependency_closure() {
        // beta -> migrate (oneshot) -> gamma(enabled); beta -> delta(disabled);
        // epsilon declares itself `before` beta. alpha is unrelated.
        let mut configs = vec![
            process_task("alpha", true),
            process_task("beta", true),
            process_task("gamma", true),
            process_task("delta", false),
            process_task("epsilon", true),
            tasks::TaskConfig {
                name: "devenv:migrate".to_string(),
                after: vec![format!("{}gamma@ready", devenv_tasks::PROCESS_TASK_PREFIX)],
                ..Default::default()
            },
        ];
        configs[1].after = vec![
            "devenv:migrate".to_string(),
            format!("{}delta@started", devenv_tasks::PROCESS_TASK_PREFIX),
        ];
        configs[4].before = vec![format!("{}beta", devenv_tasks::PROCESS_TASK_PREFIX)];

        Devenv::resolve_launch_processes(&mut configs, &["beta".to_string()]).unwrap();

        let enable = |i: usize| configs[i].process.as_ref().unwrap().start.enable;
        // gamma is reached through the oneshot and keeps its configured
        // enable; epsilon is a reversed `before` dependency.
        assert!(enable(1), "requested beta launches");
        assert!(enable(2), "gamma launches via the oneshot dependency");
        assert!(enable(4), "epsilon launches via its before edge");
        // delta is in the closure but configured disabled: stays parked
        // (beta waits on it, matching the attach semantics).
        assert!(!enable(3), "disabled dependency stays parked");
        // alpha is enabled in config but unrelated: parked.
        assert!(!enable(0), "unrelated process stays parked");
    }

    #[test]
    fn resolve_launch_processes_follows_wanted_by() {
        // beta wants configure, which needs alpha. gamma is unrelated.
        let mut configs = vec![
            process_task("alpha", true),
            process_task("beta", true),
            process_task("gamma", true),
            tasks::TaskConfig {
                name: "devenv:beta:configure".to_string(),
                after: vec![format!("{}alpha", devenv_tasks::PROCESS_TASK_PREFIX)],
                wanted_by: Some(vec![format!("{}beta", devenv_tasks::PROCESS_TASK_PREFIX)]),
                ..Default::default()
            },
        ];

        Devenv::resolve_launch_processes(&mut configs, &["beta".to_string()]).unwrap();

        let enable = |i: usize| configs[i].process.as_ref().unwrap().start.enable;
        assert!(enable(0), "alpha launches for the task beta wants");
        assert!(enable(1), "requested beta launches");
        assert!(!enable(2), "unrelated gamma is disabled");
    }

    #[test]
    fn resolve_launch_processes_rejects_unknown_names() {
        let mut configs = vec![process_task("alpha", true)];
        let err = Devenv::resolve_launch_processes(&mut configs, &["nosuch".to_string()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("not found in configuration"), "{err}");
        assert!(err.contains("nosuch"), "{err}");
    }

    #[test]
    fn resolve_launch_processes_deduplicates_names_in_first_seen_order() {
        let mut configs = vec![
            process_task("alpha", true),
            process_task("beta", true),
            process_task("gamma", true),
        ];
        let names = Devenv::resolve_launch_processes(
            &mut configs,
            &[
                "beta".to_string(),
                "alpha".to_string(),
                "beta".to_string(),
                "gamma".to_string(),
                "alpha".to_string(),
            ],
        )
        .unwrap();

        assert_eq!(names, ["beta", "alpha", "gamma"]);
    }

    #[test]
    fn complete_process_phase_mapping_preserves_terminal_states() {
        use devenv_activity::ProcessStatus as S;
        use processes::ProcessPhase as P;

        for (phase, expected) in [
            (P::NotStarted, S::NotStarted),
            (P::Stopped, S::Stopped),
            (P::Waiting, S::Waiting),
            (P::Starting, S::Starting),
            (P::Ready, S::Ready),
            (P::Stopping, S::Stopping),
            (P::Exited, S::Exited),
            (P::GaveUp, S::GaveUp),
        ] {
            assert_eq!(Devenv::phase_to_process_status(phase), expected);
        }
        assert_ne!(
            Devenv::phase_to_process_status(P::Exited),
            Devenv::phase_to_process_status(P::GaveUp)
        );
    }

    #[test]
    fn stale_daemon_guidance_only_matches_protocol_skew() {
        assert!(Devenv::is_stale_daemon_protocol_error(
            "invalid request: unknown variant `attach`"
        ));
        assert!(Devenv::is_stale_daemon_protocol_error(
            "invalid request: missing field `names`"
        ));
        assert!(!Devenv::is_stale_daemon_protocol_error(
            "process failed to launch"
        ));
        assert!(!Devenv::is_stale_daemon_protocol_error(
            "manager is shutting down"
        ));
    }

    /// R05 client half: Ctrl-C wins over an indefinitely pending Start reply,
    /// so the CLI does not wait for daemon-owned work to finish.
    #[tokio::test]
    async fn pending_start_response_exits_promptly_on_interrupt() {
        let pending = std::future::pending::<Result<processes::ApiResponse>>();

        let error = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            Devenv::await_start_response_or_interrupt(std::future::ready(()), pending),
        )
        .await
        .expect("interrupted Start client did not exit promptly")
        .expect_err("interrupted Start client unexpectedly succeeded");
        assert!(error.to_string().contains("interrupted"), "{error}");
    }

    #[test]
    fn test_print_tasks_tree_flat_hierarchy_sorted() {
        use tasks::TaskConfig;

        // Create test tasks with 2 levels of hierarchy
        let test_tasks = vec![
            // Root tasks (no dependencies)
            TaskConfig {
                name: "devenv:typecheck".to_string(),
                command: Some("echo typecheck".to_string()),
                ..Default::default()
            },
            TaskConfig {
                name: "devenv:lint".to_string(),
                command: Some("echo lint".to_string()),
                ..Default::default()
            },
            // Level 2 tasks (depend on Level 1)
            TaskConfig {
                name: "devenv:test".to_string(),
                after: vec!["devenv:lint".to_string(), "devenv:typecheck".to_string()],
                command: Some("echo test".to_string()),
                ..Default::default()
            },
            // Different namespace
            TaskConfig {
                name: "myapp:setup".to_string(),
                command: Some("echo setup".to_string()),
                ..Default::default()
            },
            TaskConfig {
                name: "myapp:build".to_string(),
                after: vec!["myapp:setup".to_string()],
                command: Some("echo build".to_string()),
                ..Default::default()
            },
            // Level 3 (deeply nested)
            TaskConfig {
                name: "myapp:package".to_string(),
                after: vec!["myapp:build".to_string()],
                command: Some("echo package".to_string()),
                ..Default::default()
            },
            // Standalone task
            TaskConfig {
                name: "cleanup".to_string(),
                command: Some("echo cleanup".to_string()),
                ..Default::default()
            },
        ];

        // Use the shared function to compute hierarchy
        let edges = tasks::compute_display_hierarchy(&test_tasks);

        // Build parent -> children mapping
        let mut children_map: HashMap<Option<&str>, Vec<&str>> = HashMap::new();
        for (parent, child) in &edges {
            children_map
                .entry(parent.as_deref())
                .or_default()
                .push(child.as_str());
        }

        // Get root tasks (those with None as parent)
        let mut roots: Vec<&str> = children_map.get(&None).cloned().unwrap_or_default();
        roots.sort();

        // Verify roots are sorted - these are entry points (tasks nothing depends on)
        assert_eq!(roots, vec!["cleanup", "devenv:test", "myapp:package"]);

        // Verify we have roots from different namespaces at the same level
        assert!(roots.iter().any(|t| t.starts_with("devenv:")));
        assert!(roots.iter().any(|t| t.starts_with("myapp:")));
        assert!(roots.iter().any(|t| !t.contains(":")));

        // Verify children are dependencies (tasks the parent depends on)
        let mut test_children: Vec<&str> = children_map
            .get(&Some("devenv:test"))
            .cloned()
            .unwrap_or_default();
        test_children.sort();
        assert_eq!(test_children, vec!["devenv:lint", "devenv:typecheck"]);

        let mut package_children: Vec<&str> = children_map
            .get(&Some("myapp:package"))
            .cloned()
            .unwrap_or_default();
        package_children.sort();
        assert_eq!(package_children, vec!["myapp:build"]);

        let mut build_children: Vec<&str> = children_map
            .get(&Some("myapp:build"))
            .cloned()
            .unwrap_or_default();
        build_children.sort();
        assert_eq!(build_children, vec!["myapp:setup"]);
    }

    #[test]
    fn test_format_tasks_json() {
        let tasks = vec![tasks::TaskConfig {
            name: "test:run".to_string(),
            description: "Run tests".to_string(),
            r#type: tasks::TaskType::Oneshot,
            after: vec!["test:build".to_string()],
            before: vec!["test:report".to_string()],
            command: Some("cargo test".to_string()),
            status: Some("test -f target/debug/app".to_string()),
            cwd: Some("crates/app".to_string()),
            exec_if_modified: vec!["src/**/*.rs".to_string()],
            ..Default::default()
        }];

        let output = format_tasks_json(&tasks).unwrap();
        let value: serde_json::Value = serde_json::from_str(&output).unwrap();

        assert_eq!(
            value,
            serde_json::json!([
                {
                    "name": "test:run",
                    "description": "Run tests",
                    "type": "oneshot",
                    "after": ["test:build"],
                    "before": ["test:report"],
                    "wantedBy": null,
                    "hasExec": true,
                    "hasStatus": true,
                    "cwd": "crates/app",
                    "execIfModified": ["src/**/*.rs"]
                }
            ])
        );
    }

    #[test]
    fn test_parse_cli_task_inputs_empty() {
        let result = parse_cli_task_inputs(&[], None).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_cli_task_inputs_key_value_string() {
        let inputs = vec!["name=hello".to_string()];
        let result = parse_cli_task_inputs(&inputs, None).unwrap();
        assert_eq!(
            result.get("name").unwrap(),
            &serde_json::Value::String("hello".to_string())
        );
    }

    #[test]
    fn test_parse_cli_task_inputs_key_value_json() {
        let inputs = vec!["count=3".to_string(), "flag=true".to_string()];
        let result = parse_cli_task_inputs(&inputs, None).unwrap();
        assert_eq!(result.get("count").unwrap(), &serde_json::json!(3));
        assert_eq!(result.get("flag").unwrap(), &serde_json::json!(true));
    }

    #[test]
    fn test_parse_cli_task_inputs_json_base() {
        let result = parse_cli_task_inputs(&[], Some(r#"{"a":1,"b":"two"}"#)).unwrap();
        assert_eq!(result.get("a").unwrap(), &serde_json::json!(1));
        assert_eq!(
            result.get("b").unwrap(),
            &serde_json::Value::String("two".to_string())
        );
    }

    #[test]
    fn test_parse_cli_task_inputs_json_override() {
        let inputs = vec!["a=99".to_string()];
        let result = parse_cli_task_inputs(&inputs, Some(r#"{"a":1,"b":"two"}"#)).unwrap();
        assert_eq!(result.get("a").unwrap(), &serde_json::json!(99));
        assert_eq!(
            result.get("b").unwrap(),
            &serde_json::Value::String("two".to_string())
        );
    }

    #[test]
    fn test_parse_cli_task_inputs_invalid_format() {
        let inputs = vec!["no_equals_sign".to_string()];
        assert!(parse_cli_task_inputs(&inputs, None).is_err());
    }

    #[test]
    fn test_parse_cli_task_inputs_empty_key() {
        let inputs = vec!["=value".to_string()];
        assert!(parse_cli_task_inputs(&inputs, None).is_err());
    }

    #[test]
    fn test_parse_cli_task_inputs_invalid_json_base() {
        assert!(parse_cli_task_inputs(&[], Some("not json")).is_err());
    }

    #[test]
    fn test_parse_cli_task_inputs_json_not_object() {
        assert!(parse_cli_task_inputs(&[], Some("[1,2,3]")).is_err());
    }

    #[test]
    fn test_merge_task_input_into_none() {
        let mut task = tasks::TaskConfig {
            name: "test".to_string(),
            ..Default::default()
        };
        let mut cli = serde_json::Map::new();
        cli.insert("key".to_string(), serde_json::json!("value"));

        merge_task_input(&mut task, &cli).unwrap();

        let obj = task.input.unwrap();
        assert_eq!(obj.get("key").unwrap(), &serde_json::json!("value"));
    }

    #[test]
    fn test_merge_task_input_shallow_merge() {
        let mut task = tasks::TaskConfig {
            name: "test".to_string(),
            input: Some(serde_json::json!({"existing": 1, "override_me": "old"})),
            ..Default::default()
        };
        let mut cli = serde_json::Map::new();
        cli.insert("override_me".to_string(), serde_json::json!("new"));
        cli.insert("added".to_string(), serde_json::json!(42));

        merge_task_input(&mut task, &cli).unwrap();

        let obj = task.input.unwrap();
        assert_eq!(obj.get("existing").unwrap(), &serde_json::json!(1));
        assert_eq!(obj.get("override_me").unwrap(), &serde_json::json!("new"));
        assert_eq!(obj.get("added").unwrap(), &serde_json::json!(42));
    }

    #[test]
    fn test_parse_env_null_separated_basic() {
        let input = b"HOME=/home/user\0LANG=en_US.UTF-8\0";
        let result = Devenv::parse_env_null_separated(input);
        assert_eq!(
            result,
            vec![
                ("HOME".to_string(), "/home/user".to_string()),
                ("LANG".to_string(), "en_US.UTF-8".to_string()),
            ]
        );
    }

    #[test]
    fn test_parse_env_null_separated_multiline_value() {
        let input =
            b"SIMPLE=value\0BASH_FUNC_my_func%%=() { echo hello\n  echo world\n}\0OTHER=val\0";
        let result = Devenv::parse_env_null_separated(input);
        assert_eq!(
            result,
            vec![
                ("SIMPLE".to_string(), "value".to_string()),
                (
                    "BASH_FUNC_my_func%%".to_string(),
                    "() { echo hello\n  echo world\n}".to_string()
                ),
                ("OTHER".to_string(), "val".to_string()),
            ]
        );
    }

    #[test]
    fn test_parse_env_null_separated_empty() {
        let result = Devenv::parse_env_null_separated(b"");
        assert!(result.is_empty());
    }

    #[test]
    fn test_is_valid_env_name() {
        assert!(Devenv::is_valid_env_name("HOME"));
        assert!(Devenv::is_valid_env_name("_PRIVATE"));
        assert!(Devenv::is_valid_env_name("var123"));
        assert!(!Devenv::is_valid_env_name("BASH_FUNC_my_func%%"));
        assert!(!Devenv::is_valid_env_name("123BAD"));
        assert!(!Devenv::is_valid_env_name("has-dashes"));
        assert!(!Devenv::is_valid_env_name(""));
    }

    #[test]
    fn test_parse_env_null_separated_value_with_equals() {
        let input = b"CONFIG=key=value=extra\0";
        let result = Devenv::parse_env_null_separated(input);
        assert_eq!(
            result,
            vec![("CONFIG".to_string(), "key=value=extra".to_string())]
        );
    }

    #[test]
    fn push_shell_fragment_skips_empty_additions() {
        let mut script = r#"eval "${shellHook:-}""#.to_string();
        push_shell_fragment(&mut script, "");
        assert_eq!(script, r#"eval "${shellHook:-}""#);
    }

    #[test]
    fn push_shell_fragment_is_noop_when_body_already_has_newline() {
        let mut script = "eval true\n".to_string();
        push_shell_fragment(&mut script, "export FOO=bar\n");
        assert_eq!(script, "eval true\nexport FOO=bar\n");
    }

    /// Reproduces the `.devenv/shell-env.sh` assembly in `prepare_shell`:
    /// `trim_end()` strips the newline after `eval "${shellHook:-}"`, and
    /// without a separator the first PATH export is glued onto that line.
    #[test]
    fn trimmed_shell_env_keeps_path_exports_on_their_own_line() {
        let output_str = concat!("export FOO=1\n", r#"eval "${shellHook:-}""#, "\n");
        let shell_env = output_str
            .trim_end()
            .trim_end_matches("exec bash")
            .trim_end_matches("exec $SHELL")
            .to_string();
        assert!(
            !shell_env.ends_with('\n'),
            "trim_end() must strip the trailing newline for this regression to apply"
        );

        let mut exports = BTreeMap::new();
        exports.insert(
            "PATH".into(),
            "/tmp/venv/bin:/tmp/Some App/bin:/usr/bin".into(),
        );
        exports.insert("VIRTUAL_ENV".into(), "/tmp/venv".into());

        let mut env_content = shell_env;
        push_shell_fragment(&mut env_content, &format_shell_exports(&exports));

        assert!(
            !env_content.contains(r#"eval "${shellHook:-}"export"#),
            "first export must not be glued onto the eval line:\n{env_content}"
        );
        let eval_line = env_content
            .lines()
            .find(|line| line.contains("shellHook"))
            .expect("eval line");
        assert_eq!(eval_line, r#"eval "${shellHook:-}""#);

        let path_line = env_content
            .lines()
            .find(|line| line.starts_with("export PATH="))
            .expect("PATH export");
        assert!(
            path_line.contains("Some App"),
            "PATH export should keep the space-containing directory: {path_line}"
        );

        // Source the assembled script and print PATH (the original glue caused
        // bash to word-split the PATH value and reject the remainder).
        env_content.push_str("printf '%s\\n' \"$PATH\"\n");
        let script_path = std::env::temp_dir().join(format!(
            "devenv-shell-env-path-spaces-{}.sh",
            std::process::id()
        ));
        std::fs::write(&script_path, &env_content).expect("write assembled env script");

        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc"])
            .arg(&script_path)
            .env_remove("shellHook")
            .output()
            .expect("run bash");
        let _ = std::fs::remove_file(&script_path);

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "bash failed: {stderr}");
        assert!(stderr.is_empty(), "bash emitted errors: {stderr}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim_end(),
            "/tmp/venv/bin:/tmp/Some App/bin:/usr/bin"
        );
    }
}
