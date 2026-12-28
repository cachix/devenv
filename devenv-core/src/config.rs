use miette::{IntoDiagnostic, Result, WrapErr, bail};
use pathdiff;
use schemars::JsonSchema;
use schematic::ConfigLoader as SchematicLoader;
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    path::{Path, PathBuf},
};

const YAML_CONFIG: &str = "devenv.yaml";
const YAML_LOCAL_CONFIG: &str = "devenv.local.yaml";

#[derive(Clone, Copy)]
struct ImportRoots<'a> {
    git_root: Option<&'a Path>,
    input_sources: &'a BTreeMap<String, PathBuf>,
}

/// Version requirement for the devenv CLI.
///
/// - `true`: CLI version must match the modules version (checked during Nix evaluation)
/// - A constraint string like `">=2.0.0"`: checked before Nix evaluation
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, schematic::Schematic)]
#[serde(untagged)]
pub enum RequireVersion {
    /// When true, CLI version must match the modules version
    Match(bool),
    /// Version constraint string (e.g., ">=2.0.0", "2.0.7")
    Constraint(String),
}

/// Configure the built-in SecretSpec requirement for the Cachix auth token.
///
/// - `true`: require the default `CACHIX_AUTH_TOKEN` secret.
/// - `false`: disable SecretSpec lookup for the Cachix auth token.
/// - A string: require a secret with that name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, schematic::Schematic)]
#[serde(untagged)]
pub enum CachixAuthToken {
    Enabled(bool),
    Name(String),
}

impl CachixAuthToken {
    /// The SecretSpec lookup name, if lookup is enabled.
    pub fn secret_name(&self) -> Option<&str> {
        match self {
            Self::Enabled(true) => Some("CACHIX_AUTH_TOKEN"),
            Self::Enabled(false) => None,
            Self::Name(name) if !name.is_empty() => Some(name),
            Self::Name(_) => None,
        }
    }

    /// Whether a missing secret should trigger the built-in requirement.
    pub fn is_required(&self) -> bool {
        match self {
            Self::Enabled(enabled) => *enabled,
            Self::Name(name) => !name.is_empty(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, schematic::Schematic)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum NixBackendType {
    #[default]
    Nix,
}

#[derive(schematic::Config, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct AndroidSdkConfig {
    /// Accept the Android SDK license.
    /// Can also be set via the `NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE=1` environment variable.
    ///
    /// Default: `false`.
    #[serde(skip_serializing_if = "is_false", default = "false_default")]
    #[setting(alias = "acceptLicense", merge = schematic::merge::replace)]
    pub accept_license: bool,
}

#[derive(schematic::Config, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct NixpkgsConfig {
    /// Allow unfree packages.
    ///
    /// Default: `false`.
    ///
    /// Added in 1.7.
    #[serde(skip_serializing_if = "is_false", default = "false_default")]
    #[setting(alias = "allowUnfree", merge = schematic::merge::replace)]
    pub allow_unfree: bool,
    /// Allow packages that are not supported on the current system.
    ///
    /// Default: `false`.
    ///
    /// Added in 2.0.5.
    #[serde(skip_serializing_if = "is_false", default = "false_default")]
    #[setting(alias = "allowUnsupportedSystem", merge = schematic::merge::replace)]
    pub allow_unsupported_system: bool,
    /// Allow packages marked as broken.
    ///
    /// Default: `false`.
    ///
    /// Added in 1.7.
    #[serde(skip_serializing_if = "is_false", default = "false_default")]
    #[setting(alias = "allowBroken", merge = schematic::merge::replace)]
    pub allow_broken: bool,
    /// Allow packages not built from source.
    ///
    /// Default: `true` (nixpkgs default).
    #[serde(skip_serializing_if = "is_false", default = "false_default")]
    #[setting(alias = "allowNonSource", merge = schematic::merge::replace)]
    pub allow_non_source: bool,
    /// Enable CUDA support for nixpkgs.
    ///
    /// Default: `false`.
    ///
    /// Added in 1.7.
    #[serde(skip_serializing_if = "is_false", default = "false_default")]
    #[setting(alias = "cudaSupport", merge = schematic::merge::replace)]
    pub cuda_support: bool,
    /// Select CUDA capabilities for nixpkgs.
    ///
    /// Default: `[]`.
    ///
    /// Added in 1.7.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    #[setting(alias = "cudaCapabilities", merge = schematic::merge::append_vec)]
    pub cuda_capabilities: Vec<String>,
    /// Enable ROCm support for nixpkgs.
    ///
    /// Default: `false`.
    ///
    /// Added in 2.0.7.
    #[serde(skip_serializing_if = "is_false", default = "false_default")]
    #[setting(alias = "rocmSupport", merge = schematic::merge::replace)]
    pub rocm_support: bool,
    /// A list of insecure permitted packages.
    ///
    /// Default: `[]`.
    ///
    /// Added in 1.7.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    #[setting(alias = "permittedInsecurePackages", merge = schematic::merge::append_vec)]
    pub permitted_insecure_packages: Vec<String>,
    /// A list of unfree packages to allow by name.
    ///
    /// Default: `[]`.
    ///
    /// Added in 1.9.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    #[setting(alias = "permittedUnfreePackages")]
    pub permitted_unfree_packages: Vec<String>,
    /// A list of license names to allow.
    /// Uses nixpkgs license attribute names (e.g. `gpl3Only`, `mit`, `asl20`).
    /// See [nixpkgs license list](https://github.com/NixOS/nixpkgs/blob/master/lib/licenses/licenses.nix).
    ///
    /// Default: `[]`.
    #[serde(skip_serializing, default)]
    #[setting(alias = "allowlistedLicenses", merge = schematic::merge::append_vec)]
    pub allowlisted_licenses: Vec<String>,
    /// A list of license names to block.
    /// Uses nixpkgs license attribute names (e.g. `unfree`, `bsl11`).
    /// See [nixpkgs license list](https://github.com/NixOS/nixpkgs/blob/master/lib/licenses/licenses.nix).
    ///
    /// Default: `[]`.
    #[serde(skip_serializing, default)]
    #[setting(alias = "blocklistedLicenses", merge = schematic::merge::append_vec)]
    pub blocklisted_licenses: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[setting(nested)]
    pub android_sdk: Option<AndroidSdkConfig>,
}

#[derive(schematic::Config, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct Input {
    /// URI specification of the input.
    /// See [Supported URI formats](/inputs/#supported-uri-formats).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub url: Option<String>,
    /// Does the input contain `flake.nix` or `devenv.nix`.
    ///
    /// Default: `true`.
    #[serde(skip_serializing_if = "is_true", default = "true_default")]
    #[setting(default = true)]
    pub flake: bool,
    /// Another input to "inherit" from by name.
    /// See [Following inputs](/inputs/#following-inputs).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub follows: Option<String>,
    /// Override nested inputs by name.
    /// See [Following inputs](/inputs/#following-inputs).
    ///
    /// Opaque.
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub inputs: BTreeMap<String, Input>,
    /// A list of overlays to include from the input.
    /// See [Overlays](/overlays/).
    ///
    /// Default: `[]`.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub overlays: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, JsonSchema)]
pub struct FlakeInput {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub follows: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub inputs: BTreeMap<String, Input>,
    #[serde(skip_serializing_if = "is_true", default = "true_default")]
    pub flake: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub enum FlakeInputError {
    UrlAndFollowsBothSet,
}

impl fmt::Display for FlakeInputError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            FlakeInputError::UrlAndFollowsBothSet => {
                write!(f, "url and follows cannot both be set for the same input")
            }
        }
    }
}

impl TryFrom<&Input> for FlakeInput {
    type Error = FlakeInputError;

    fn try_from(input: &Input) -> Result<Self, Self::Error> {
        if input.url.is_some() && input.follows.is_some() {
            return Err(Self::Error::UrlAndFollowsBothSet);
        }

        Ok(FlakeInput {
            url: input.url.clone(),
            follows: input.follows.clone(),
            inputs: input.inputs.clone(),
            flake: input.flake,
        })
    }
}

#[derive(schematic::Config, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Clean {
    /// Clean the environment when entering the shell.
    ///
    /// Default: `false`.
    ///
    /// Added in 1.0.
    pub enabled: bool,
    /// A list of environment variables to keep when cleaning the environment.
    ///
    /// Default: `[]`.
    ///
    /// Added in 1.0.
    pub keep: Vec<String>,
    // TODO: executables?
}

impl Clean {
    /// Variables devenv requires internally and must survive env cleaning.
    /// `_DEVENV_HOOK_DIR` marks shells spawned by `devenv hook`; the shell
    /// hooks rely on its presence to know whether `cd`-ing out of the
    /// project should exit the current shell.
    const ALWAYS_KEEP: &'static [&'static str] = &["_DEVENV_HOOK_DIR"];

    /// Return host environment variables filtered by the clean/keep settings.
    ///
    /// When `enabled`, only variables whose name appears in `keep` or
    /// `ALWAYS_KEEP` are returned. Otherwise every host variable is returned.
    pub fn kept_env_vars(&self) -> HashMap<String, String> {
        let vars = std::env::vars();
        if self.enabled {
            let keep: HashSet<&str> = self
                .keep
                .iter()
                .map(|s| s.as_str())
                .chain(Self::ALWAYS_KEEP.iter().copied())
                .collect();
            vars.filter(|(key, _)| keep.contains(key.as_str()))
                .collect()
        } else {
            vars.collect()
        }
    }
}

#[derive(schematic::Config, Clone, Serialize, Debug, JsonSchema)]
#[config(allow_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct Nixpkgs {
    #[serde(flatten)]
    #[setting(nested)]
    pub config_: NixpkgsConfig,
    /// Per-platform nixpkgs configuration.
    /// Accepts the same options as `nixpkgs`.
    ///
    /// Opaque.
    ///
    /// Added in 1.7.
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    // TODO(v3.0): remove deprecated alias
    #[setting(alias = "per-platform", nested, merge = schematic::merge::merge_btreemap)]
    pub per_platform: BTreeMap<String, NixpkgsConfig>,
}

#[derive(schematic::Config, Clone, Serialize, Debug, JsonSchema)]
#[config(allow_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct Config {
    /// Version requirement for the devenv CLI.
    /// Set to `true` to enforce that the CLI version matches the modules version
    /// (from the `devenv` input), or use a constraint string with operators
    /// (`>=`, `<=`, `>`, `<`, `=`, or a bare version for an exact match).
    ///
    /// Added in 2.1.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[setting(merge = schematic::merge::replace)]
    pub require_version: Option<RequireVersion>,
    /// Map of Nix inputs.
    /// See [Inputs](/inputs/).
    ///
    /// Default: `inputs.nixpkgs.url: github:cachix/devenv-nixpkgs/rolling`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    #[setting(nested, merge = schematic::merge::merge_btreemap)]
    pub inputs: BTreeMap<String, Input>,
    // Deprecated top-level nixpkgs settings — deprecated since 2.0.
    // Read inside `nixpkgs_config()` under `#[allow(deprecated)]`.
    // TODO(v3.0): remove these fields and the `allow(deprecated)` shim.
    #[deprecated(since = "2.0.0", note = "use `nixpkgs.allow_unfree` instead")]
    #[serde(skip_serializing_if = "is_false", default = "false_default")]
    #[setting(alias = "allowUnfree", merge = schematic::merge::replace)]
    pub allow_unfree: bool,
    #[deprecated(
        since = "2.0.0",
        note = "use `nixpkgs.allow_unsupported_system` instead"
    )]
    #[serde(skip_serializing_if = "is_false", default = "false_default")]
    #[setting(alias = "allowUnsupportedSystem", merge = schematic::merge::replace)]
    pub allow_unsupported_system: bool,
    #[deprecated(since = "2.0.0", note = "use `nixpkgs.allow_broken` instead")]
    #[serde(skip_serializing_if = "is_false", default = "false_default")]
    #[setting(alias = "allowBroken", merge = schematic::merge::replace)]
    pub allow_broken: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[setting(nested)]
    pub nixpkgs: Option<Nixpkgs>,
    /// A list of relative paths, absolute paths, or references to inputs to import `devenv.nix` and `devenv.yaml` files.
    /// See [Composing using imports](/composing-using-imports/).
    ///
    /// Default: `[]`.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    #[setting(merge = schematic::merge::append_vec)]
    pub imports: Vec<String>,
    #[deprecated(
        since = "2.0.0",
        note = "use `nixpkgs.permitted_insecure_packages` instead"
    )]
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    #[setting(alias = "permittedInsecurePackages", merge = schematic::merge::append_vec)]
    pub permitted_insecure_packages: Vec<String>,
    #[setting(nested)]
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub clean: Option<Clean>,
    /// Relax the hermeticity of the environment.
    ///
    /// Default: `false`.
    ///
    /// Added in 1.0.
    #[serde(skip_serializing_if = "is_false", default = "false_default")]
    #[setting(merge = schematic::merge::replace)]
    pub impure: bool,
    /// Select the Nix backend used to evaluate `devenv.nix`.
    ///
    /// Default: `nix`.
    #[serde(default, skip_serializing_if = "is_default")]
    #[setting(merge = schematic::merge::replace)]
    pub backend: NixBackendType,
    #[setting(nested)]
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub secretspec: Option<SecretspecConfig>,
    /// Default profile to activate.
    /// Can be overridden by `--profile` CLI flag.
    /// See [Profiles](/profiles/).
    ///
    /// Added in 1.11.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[setting(merge = schematic::merge::replace)]
    pub profile: Option<String>,
    /// Enable auto-reload of the shell when files change.
    /// Can be overridden by `--reload` or `--no-reload` CLI flags.
    ///
    /// Default: `true`.
    ///
    /// Added in 2.0.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[setting(merge = schematic::merge::replace)]
    pub reload: Option<bool>,
    /// Show the `(devenv)` prefix in the interactive shell prompt.
    /// Set to `false` when using a custom prompt such as Starship.
    /// Overrides the global user configuration.
    ///
    /// Default: `true`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[setting(merge = schematic::merge::replace)]
    pub prompt_prefix: Option<bool>,
    /// Keep the command history of interactive `devenv shell` sessions in
    /// the project's `.devenv` directory instead of the user's global
    /// history. Overrides the global user configuration.
    ///
    /// Default: `false`.
    ///
    /// Added in 2.4.1.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[setting(merge = schematic::merge::replace)]
    pub project_history: Option<bool>,
    /// Error if a port is already in use instead of auto-allocating the next available port.
    /// Can be overridden by `--strict-ports` or `--no-strict-ports` CLI flags.
    ///
    /// Default: `false`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[setting(alias = "strictPorts", merge = schematic::merge::replace)]
    pub strict_ports: Option<bool>,
    /// Default interactive shell to use when entering the devenv environment.
    /// Can be overridden by the `--shell` CLI flag.
    /// Falls back to the `$SHELL` environment variable, then `bash`.
    ///
    /// Supported values: `bash`, `zsh`, `fish`, `nu`. Any other value falls back to `bash`.
    ///
    /// Default: `$SHELL` or `bash`.
    ///
    /// Added in 2.1.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[setting(merge = schematic::merge::replace)]
    pub shell: Option<String>,
    /// Git repository root path (not serialized, computed during load)
    #[serde(skip)]
    pub git_root: Option<PathBuf>,
}

#[derive(schematic::Config, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct SecretspecConfig {
    /// Enable [secretspec integration](/integrations/secretspec/).
    ///
    /// Default: `false`.
    ///
    /// Added in 1.8.
    #[serde(skip_serializing_if = "is_false", default = "false_default")]
    #[setting(default = false)]
    pub enable: bool,
    /// Secretspec profile name to use.
    ///
    /// Added in 1.8.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub profile: Option<String>,
    /// Secretspec provider to use.
    ///
    /// Added in 1.8.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub provider: Option<String>,
    /// Require the Cachix auth token through SecretSpec when
    /// `CACHIX_AUTH_TOKEN` is not set in the environment.
    ///
    /// Set to `true` to use the built-in `CACHIX_AUTH_TOKEN` secret name,
    /// `false` to disable SecretSpec lookup, or a string to use a custom
    /// secret name. No declaration in `secretspec.toml` is required.
    ///
    /// Default: unset.
    ///
    /// Added in 2.2.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub cachix_auth_token: Option<CachixAuthToken>,
}

impl From<&Path> for Config {
    fn from(path: &Path) -> Self {
        Self::load_from(path).expect("Failed to load config with imports")
    }
}

impl From<PathBuf> for Config {
    fn from(path: PathBuf) -> Self {
        Self::from(path.as_path())
    }
}

/// An out-of-tree configuration merged below the project's configuration.
#[derive(Clone, Copy, Debug)]
pub enum ConfigSource<'a> {
    /// A live directory. Its Git root is detected from the filesystem.
    Local(&'a Path),
    /// A fetched directory, with an explicit repository root because store
    /// trees do not retain Git metadata.
    Fetched {
        directory: &'a Path,
        repository_root: &'a Path,
    },
}

/// Loads a project's YAML graph without fetching inputs or accessing a Nix store.
///
/// Source configuration merges below the project's configuration. Relative
/// source inputs and imports resolve from the source directory, and its
/// `devenv.nix` module is included even when it has no YAML configuration.
/// Locked input locations let the loader discover YAML from input-style imports.
///
/// ```no_run
/// use std::path::Path;
/// use devenv_core::config::{ConfigLoader, ConfigSource};
///
/// let config = ConfigLoader::new(Path::new("."))
///     .with_source(ConfigSource::Local(Path::new("../shared")))
///     .load()?;
/// # Ok::<(), miette::Report>(())
/// ```
pub struct ConfigLoader<'a> {
    root: &'a Path,
    source: Option<ConfigSource<'a>>,
    input_sources: Option<&'a BTreeMap<String, PathBuf>>,
}

impl<'a> ConfigLoader<'a> {
    pub fn new(root: &'a Path) -> Self {
        Self {
            root,
            source: None,
            input_sources: None,
        }
    }

    pub fn with_source(mut self, source: ConfigSource<'a>) -> Self {
        self.source = Some(source);
        self
    }

    /// Supply selected input roots, already including any flake `dir` parameter.
    pub fn with_input_sources(mut self, sources: &'a BTreeMap<String, PathBuf>) -> Self {
        self.input_sources = Some(sources);
        self
    }

    pub fn load(self) -> Result<Config> {
        Config::load_sources(self)
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        Self::load_from("./")
    }

    /// Loads configuration from a directory path, including all imported configurations.
    ///
    /// This method recursively loads the base `devenv.yaml` file and all configurations
    /// referenced in the `imports` field. Configurations are merged according to their
    /// field-specific merge strategies. Use [`ConfigLoader`] to also include an
    /// out-of-tree source or locked input locations.
    ///
    /// # Arguments
    /// * `path` - The directory containing the base `devenv.yaml` file
    ///
    /// # Returns
    /// The loaded and merged configuration
    ///
    /// # Errors
    /// Returns an error if:
    /// - A configuration file cannot be parsed
    /// - An import path cannot be resolved
    /// - Circular imports are detected (handled automatically)
    /// - Import depth exceeds the maximum limit
    pub fn load_from<P>(path: P) -> Result<Self>
    where
        P: AsRef<Path>,
    {
        ConfigLoader::new(path.as_ref()).load()
    }

    fn load_sources(context: ConfigLoader<'_>) -> Result<Self> {
        let base_path = context.root;
        let (source_dir, source_repository_root) = match context.source {
            None => (None, None),
            Some(ConfigSource::Local(directory)) => (Some(directory), None),
            Some(ConfigSource::Fetched {
                directory,
                repository_root,
            }) => (Some(directory), Some(repository_root)),
        };
        let empty_sources = BTreeMap::new();
        let input_sources = context.input_sources.unwrap_or(&empty_sources);
        let base_yaml = base_path.join(YAML_CONFIG);

        // Collect imported yaml files only (not the base). These are merged
        // first, with the base loaded after them so base definitions take
        // precedence over imports.
        let mut imported_yamls = Vec::new();
        let mut dir_only_imports = Vec::new();
        let mut visited = HashSet::new();

        if base_yaml.exists() {
            let canonical_base =
                base_yaml
                    .canonicalize()
                    .into_diagnostic()
                    .wrap_err_with(|| {
                        format!("Failed to canonicalize base path: {}", base_yaml.display())
                    })?;
            visited.insert(canonical_base);
        }

        // Load the base config first to get the imports
        let mut temp_loader = SchematicLoader::<Config>::new();
        temp_loader
            .file_optional(&base_yaml)
            .into_diagnostic()
            .wrap_err_with(|| {
                format!("Failed to load configuration file: {}", base_yaml.display())
            })?;
        let temp_result = temp_loader.load().into_diagnostic().wrap_err_with(|| {
            format!(
                "Failed to parse configuration from: {}",
                base_yaml.display()
            )
        })?;

        // Detect git repository root for import resolution
        let git_root = Self::detect_git_root(base_path);

        // Out-of-tree source (`--from path:...`): collect its devenv.yaml
        // graph, rooted and security-checked at the source directory. Its
        // configs merge below everything local, and its imports re-emerge as
        // absolute `path:` imports so modules load from the live source tree.
        let mut source_yamls = Vec::new();
        let mut source_dir_only_imports = Vec::new();
        let mut source_module_imports = Vec::new();
        let source_dir_canon = source_dir.and_then(|dir| dir.canonicalize().ok());
        let detected_source_repository_root = source_dir
            .filter(|_| source_repository_root.is_none())
            .and_then(Self::detect_git_root);
        let source_repository_root =
            source_repository_root.or(detected_source_repository_root.as_deref());
        let source_containment_root = source_repository_root
            .or(source_dir)
            .and_then(|root| root.canonicalize().ok());
        if let Some(source_dir) = source_dir {
            for source_yaml in [YAML_CONFIG, YAML_LOCAL_CONFIG]
                .map(|name| source_dir.join(name))
                .into_iter()
                .filter(|path| path.exists())
            {
                let canonical =
                    source_yaml
                        .canonicalize()
                        .into_diagnostic()
                        .wrap_err_with(|| {
                            format!(
                                "Failed to canonicalize source path: {}",
                                source_yaml.display()
                            )
                        })?;
                visited.insert(canonical);

                let mut source_loader = SchematicLoader::<Config>::new();
                source_loader
                    .file_optional(&source_yaml)
                    .into_diagnostic()
                    .wrap_err_with(|| {
                        format!(
                            "Failed to load source configuration: {}",
                            source_yaml.display()
                        )
                    })?;
                let source_result = source_loader.load().into_diagnostic().wrap_err_with(|| {
                    format!(
                        "Failed to parse source configuration: {}",
                        source_yaml.display()
                    )
                })?;

                // The source's imports merge below the source's own yaml.
                Self::collect_import_files(
                    &source_result.config.imports,
                    source_dir,
                    ImportRoots {
                        git_root: source_repository_root,
                        input_sources,
                    },
                    &mut source_yamls,
                    &mut source_dir_only_imports,
                    &mut visited,
                    0,
                )?;
                source_yamls.push(source_yaml);

                // Imported directories without their own devenv.yaml still
                // contribute a devenv.nix module.
                for import_dir in &source_dir_only_imports {
                    let resolved = import_dir
                        .canonicalize()
                        .unwrap_or_else(|_| import_dir.to_path_buf());
                    source_module_imports.push(format!("path:{}", resolved.display()));
                }

                // Its file imports become absolute module imports, whether or
                // not they carry a devenv.yaml (mirrors how base-config file
                // imports pass through below).
                for import in &source_result.config.imports {
                    if Self::is_file_import(import) {
                        let resolved = Self::resolve_import_path(
                            import,
                            source_dir,
                            source_repository_root,
                            input_sources,
                        )?
                        .expect("file imports always resolve");
                        let resolved = resolved.canonicalize().unwrap_or(resolved);
                        source_module_imports.push(format!("path:{}", resolved.display()));
                    }
                }
            }

            // The source module itself (devenv.nix plus devenv.local.nix at
            // eval time), imported live even when the source has no yaml.
            let canonical = source_dir_canon
                .clone()
                .unwrap_or_else(|| source_dir.to_path_buf());
            source_module_imports.push(format!("path:{}", canonical.display()));
        }

        // Recursively collect imported yaml files (loaded first, lowest priority)
        Self::collect_import_files(
            &temp_result.config.imports,
            base_path,
            ImportRoots {
                git_root: git_root.as_deref(),
                input_sources,
            },
            &mut imported_yamls,
            &mut dir_only_imports,
            &mut visited,
            0,
        )?;

        // Load the source first, then imports, then base last so base takes
        // precedence.
        let load_order = source_yamls
            .iter()
            .chain(imported_yamls.iter())
            .chain(base_yaml.exists().then_some(&base_yaml));

        // Load all configs and track which inputs come from which config file.
        // This is needed to correctly normalize relative URLs.
        let mut loader = SchematicLoader::<Config>::new();
        let mut input_source_dirs: HashMap<String, PathBuf> = HashMap::new();

        for yaml_file in load_order {
            let config_dir = yaml_file.parent().unwrap_or(Path::new(".")).to_path_buf();

            // Load this config file to see what inputs it defines
            let mut single_loader = SchematicLoader::<Config>::new();
            single_loader
                .file_optional(yaml_file)
                .into_diagnostic()
                .wrap_err_with(|| {
                    format!("Failed to load configuration file: {}", yaml_file.display())
                })?;
            let single_result = single_loader.load().into_diagnostic().wrap_err_with(|| {
                format!(
                    "Failed to parse configuration from: {}",
                    yaml_file.display()
                )
            })?;

            // Record the source directory for each input defined in this config.
            // Later configs take precedence (base overrides imports).
            for (input_name, input) in &single_result.config.inputs {
                if input.url.is_some() {
                    input_source_dirs.insert(input_name.clone(), config_dir.clone());
                }
            }

            loader
                .file_optional(yaml_file)
                .into_diagnostic()
                .wrap_err_with(|| {
                    format!("Failed to load configuration file: {}", yaml_file.display())
                })?;
        }

        // Load devenv.local.yaml last (if it exists) to allow local overrides
        let local_yaml = base_path.join(YAML_LOCAL_CONFIG);
        if local_yaml.exists() {
            // Track inputs from local yaml too
            let mut local_loader = SchematicLoader::<Config>::new();
            local_loader
                .file_optional(&local_yaml)
                .into_diagnostic()
                .wrap_err_with(|| {
                    format!(
                        "Failed to load local configuration file: {}",
                        local_yaml.display()
                    )
                })?;
            if let Ok(local_result) = local_loader.load().into_diagnostic() {
                for (input_name, input) in &local_result.config.inputs {
                    if input.url.is_some() {
                        input_source_dirs.insert(input_name.clone(), base_path.to_path_buf());
                    }
                }
            }
        }
        loader
            .file_optional(&local_yaml)
            .into_diagnostic()
            .wrap_err_with(|| {
                format!(
                    "Failed to load local configuration file: {}",
                    local_yaml.display()
                )
            })?;

        let result = loader
            .load()
            .into_diagnostic()
            .wrap_err("Failed to load and merge all configuration files")?;

        let mut config = result.config;

        // Emit a canonicalized `path:` URL for a resolved input path; `None`
        // when canonicalization fails (the caller then leaves the URL as-is).
        let canonical_url = |resolved: &Path, query_suffix: &str| -> Option<String> {
            resolved
                .canonicalize()
                .ok()
                .map(|c| format!("path:{}{}", c.display(), query_suffix))
        };

        // Normalize relative URLs in inputs using the tracked source directories
        for (name, input) in config.inputs.iter_mut() {
            if let Some(url) = &input.url {
                let (had_prefix, full_path_str) = if let Some(stripped) = url.strip_prefix("path:")
                {
                    (true, stripped)
                } else if url.starts_with("./") || url.starts_with("../") {
                    (false, url.as_str())
                } else {
                    continue;
                };

                // Separate path from query parameters (e.g., ".?dir=src/modules" -> ".", "?dir=src/modules")
                let (path_str, query_params) = full_path_str
                    .split_once('?')
                    .map_or((full_path_str, ""), |(p, q)| (p, q));

                let query_suffix = if query_params.is_empty() {
                    String::new()
                } else {
                    format!("?{}", query_params)
                };

                // Check if this was an absolute path (starts with / after stripping path: prefix)
                // path:///foo and path:/foo are both absolute paths
                let was_absolute = path_str.starts_with('/');

                // Use the tracked source directory for this input, or fall back to base_path
                let input_dir = input_source_dirs
                    .get(name)
                    .map(|p| p.as_path())
                    .unwrap_or(base_path);
                let resolved = input_dir.join(path_str);

                // Inputs defined by out-of-tree source configs resolve against
                // the live source tree; emit them absolute so they stay valid
                // from the project root (relative escapes also break under
                // lazy-trees).
                let from_source_side =
                    source_containment_root.as_ref().is_some_and(|root| {
                        input_dir
                            .canonicalize()
                            .is_ok_and(|dir| dir.starts_with(root))
                    }) || Self::containing_input_source(input_dir, input_sources).is_some();
                if from_source_side {
                    if let Some(url) = canonical_url(&resolved, &query_suffix) {
                        input.url = Some(url);
                    }
                    // If canonicalization fails, leave the URL unchanged
                    continue;
                }

                if let Some(rel_to_base) = Self::normalize_path(&resolved, base_path) {
                    // If the original path was absolute and the result would escape the base
                    // directory (starts with ../), preserve the absolute path instead.
                    // This is necessary for lazy-trees mode in Nix, which can't access
                    // paths outside the flake root via relative paths.
                    let is_outside_base = rel_to_base.starts_with("../");
                    if was_absolute && is_outside_base {
                        // Preserve the absolute path - canonicalize it first
                        if let Some(url) = canonical_url(&resolved, &query_suffix) {
                            input.url = Some(url);
                        }
                        // If canonicalization fails, leave the URL unchanged
                    } else {
                        let new_url = if had_prefix {
                            let stripped = rel_to_base.strip_prefix("./").unwrap_or(&rel_to_base);
                            // Use "." for current directory when strip_prefix results in empty string
                            let path_part = if stripped.is_empty() { "." } else { stripped };
                            format!("path:{}{}", path_part, query_suffix)
                        } else {
                            format!("{}{}", rel_to_base, query_suffix)
                        };
                        input.url = Some(new_url);
                    }
                }
            }
        }

        // Rebuild imports: normalize file imports we loaded, preserve everything else
        let mut final_imports = Vec::new();
        let mut seen = HashSet::new();

        // Out-of-tree source: its yaml dirs and file imports enter as absolute
        // `path:` imports so modules load from the live source tree.
        for yaml_path in &source_yamls {
            if let Some(dir) = yaml_path.parent() {
                let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
                let import = format!("path:{}", dir.display());
                if seen.insert(import.clone()) {
                    final_imports.push(import);
                }
            }
        }
        for import in source_module_imports {
            if seen.insert(import.clone()) {
                final_imports.push(import);
            }
        }

        // Add all loaded file imports (normalized).
        for yaml_path in &imported_yamls {
            if let Some(import_dir) = yaml_path.parent()
                && let Some(normalized) =
                    Self::normalize_import_path(import_dir, base_path, input_sources)
                && seen.insert(normalized.clone())
            {
                final_imports.push(normalized);
            }
        }

        // Add directories that were imported (at any depth) but have no
        // devenv.yaml of their own. There's nothing to merge, but their
        // devenv.nix should still be loaded.
        for import_dir in &dir_only_imports {
            if let Some(normalized) =
                Self::normalize_import_path(import_dir, base_path, input_sources)
                && seen.insert(normalized.clone())
            {
                final_imports.push(normalized);
            }
        }

        // Add imports from base config that weren't loaded as files
        for import in &temp_result.config.imports {
            let normalized = if import.starts_with('/') {
                // Transform git-root path to relative path
                if let Some(root) = &git_root {
                    let absolute_path = root.join(import.strip_prefix('/').unwrap());
                    Self::normalize_path(&absolute_path, base_path)
                        .unwrap_or_else(|| import.clone())
                } else {
                    import.clone()
                }
            } else {
                import.clone()
            };

            if seen.insert(normalized.clone()) {
                final_imports.push(normalized);
            }
        }

        // Add non-file-based imports from merged config
        for import in &config.imports {
            if !Self::is_file_import(import) && seen.insert(import.clone()) {
                final_imports.push(import.clone());
            }
        }

        config.imports = final_imports;
        config.git_root = git_root;

        Ok(config)
    }

    /// Check that `current` (e.g. "2.0.7") satisfies the version requirement in
    /// `devenv.yaml`. No-op when no requirement is set or when `require_version: true`
    /// (deferred to Nix evaluation where the modules version is available).
    pub fn check_version(&self, current: &str) -> Result<()> {
        let constraint = match &self.require_version {
            // Match(_) is either disabled (false) or deferred to Nix eval (true)
            None | Some(RequireVersion::Match(_)) => return Ok(()),
            Some(RequireVersion::Constraint(c)) => c,
        };

        // Bare version "2.0.7" means exact match; semver crate treats it as "^2.0.7"
        let req_str = if constraint.starts_with('>')
            || constraint.starts_with('<')
            || constraint.starts_with('=')
        {
            constraint.clone()
        } else {
            format!("={constraint}")
        };

        let cur = Self::parse_version(current)
            .wrap_err_with(|| format!("Failed to parse current devenv version '{current}'"))?;
        let req = VersionReq::parse(&req_str)
            .into_diagnostic()
            .wrap_err_with(|| {
                format!("Failed to parse version constraint '{constraint}' in devenv.yaml")
            })?;

        if !req.matches(&cur) {
            bail!(
                "devenv version {current} does not satisfy the constraint '{constraint}' in devenv.yaml"
            );
        }

        Ok(())
    }

    /// Returns true when `require_version: true` is set, meaning the Nix modules
    /// should assert that CLI version matches the modules version.
    pub fn requires_version_match(&self) -> bool {
        matches!(&self.require_version, Some(RequireVersion::Match(true)))
    }

    /// Parse a version string, accepting "X.Y" (appending ".0") and "X.Y.Z".
    fn parse_version(s: &str) -> Result<Version> {
        // semver crate requires X.Y.Z; support X.Y by appending .0
        let normalized = if s.matches('.').count() == 1 {
            format!("{s}.0")
        } else {
            s.to_string()
        };
        Version::parse(&normalized)
            .into_diagnostic()
            .wrap_err_with(|| format!("expected version format X.Y or X.Y.Z, got '{s}'"))
    }

    /// Detects the git repository root starting from the given path.
    ///
    /// # Arguments
    /// * `start_path` - The directory to start searching from
    ///
    /// # Returns
    /// Some(PathBuf) with the git root if found, None otherwise
    fn detect_git_root(start_path: &Path) -> Option<PathBuf> {
        std::process::Command::new("git")
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(start_path)
            .output()
            .ok()
            .and_then(|output| {
                if output.status.success() {
                    let path_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    Some(PathBuf::from(path_str))
                } else {
                    None
                }
            })
    }

    /// Checks if an import is a file-based import (relative or absolute path).
    fn is_file_import(import: &str) -> bool {
        import.starts_with("./") || import.starts_with("../") || import.starts_with('/')
    }

    /// Names of declared inputs referenced by `imports`.
    ///
    /// These are the only inputs the backend needs to materialize while
    /// composing YAML, avoiding an eager fetch of unrelated inputs such as
    /// nixpkgs.
    pub fn input_import_names(&self) -> BTreeSet<String> {
        self.imports
            .iter()
            .filter(|import| !Self::is_file_import(import) && !import.starts_with("path:"))
            .filter_map(|import| import.split('/').next())
            .filter(|name| self.inputs.contains_key(*name))
            .map(str::to_owned)
            .collect()
    }

    /// Find the most specific locked input source containing `path`.
    fn containing_input_source<'a>(
        path: &Path,
        input_sources: &'a BTreeMap<String, PathBuf>,
    ) -> Option<(&'a str, &'a Path)> {
        let canonical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        input_sources
            .iter()
            .filter(|(_, root)| canonical_path.starts_with(root))
            .max_by_key(|(_, root)| root.components().count())
            .map(|(name, root)| (name.as_str(), root.as_path()))
    }

    /// Render a resolved module path relative to an input when possible, and
    /// relative to the project otherwise.
    fn normalize_import_path(
        source: &Path,
        base: &Path,
        input_sources: &BTreeMap<String, PathBuf>,
    ) -> Option<String> {
        if let Some((name, root)) = Self::containing_input_source(source, input_sources) {
            let source = source
                .canonicalize()
                .unwrap_or_else(|_| source.to_path_buf());
            let relative = source.strip_prefix(root).ok()?;
            if relative.as_os_str().is_empty() {
                Some(name.to_string())
            } else {
                Some(format!("{name}/{}", relative.display()))
            }
        } else {
            Self::normalize_path(source, base)
        }
    }

    /// Normalizes a path relative to a base directory.
    /// Returns a path string with ./ prefix for local paths, or no prefix for ../ paths.
    fn normalize_path(source: &Path, base: &Path) -> Option<String> {
        let canonical_source = source.canonicalize().ok();
        let canonical_base = base.canonicalize().ok();

        match (canonical_source, canonical_base) {
            (Some(src), Some(base_canon)) => pathdiff::diff_paths(&src, &base_canon).map(|rel| {
                let rel_str = rel.display().to_string();
                if rel_str.starts_with("../") || rel_str.starts_with("..\\") {
                    rel_str
                } else {
                    format!("./{}", rel_str)
                }
            }),
            _ => {
                // Fallback if canonicalization fails
                pathdiff::diff_paths(source, base).map(|rel| {
                    let rel_str = rel.display().to_string();
                    if rel_str.starts_with("../") || rel_str.starts_with("..\\") {
                        rel_str
                    } else {
                        format!("./{}", rel_str)
                    }
                })
            }
        }
    }

    /// Validates that an import path stays within a security root.
    fn validate_within_root(
        import_path: &Path,
        security_root: &Path,
        import: &str,
        git_root: Option<&Path>,
    ) -> Result<()> {
        let canonical_root = match security_root.canonicalize() {
            Ok(root) => root,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // The path will be validated when the security root exists.
                return Ok(());
            }
            Err(error) => {
                return Err(error).into_diagnostic().wrap_err_with(|| {
                    format!(
                        "Failed to canonicalize security root {}",
                        security_root.display()
                    )
                });
            }
        };

        let abs_import = match import_path.canonicalize() {
            Ok(import) => import,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                // Soft-canonicalize a missing import so the prefix comparison
                // against the canonicalized root isn't defeated by a symlinked
                // base path (e.g. /var -> /private/var on macOS).
                // NotADirectory is a flavor of missing: input-style imports
                // (e.g. `foo/bar` for input `foo`) may collide with a regular
                // file named `foo` in the project root.
                let import = if import_path.is_absolute() {
                    import_path.to_path_buf()
                } else {
                    std::env::current_dir()
                        .into_diagnostic()
                        .wrap_err("Failed to get current directory")?
                        .join(import_path)
                };
                Self::soft_canonicalize(&import)?
            }
            Err(error) => {
                return Err(error).into_diagnostic().wrap_err_with(|| {
                    format!(
                        "Failed to canonicalize import path {}",
                        import_path.display()
                    )
                });
            }
        };

        if !abs_import.starts_with(&canonical_root) {
            bail!(
                "Import path '{}' resolves outside the {} which is not allowed. Imports must stay within the {}.",
                import,
                if git_root.is_some() {
                    "git repository"
                } else {
                    "base directory"
                },
                if git_root.is_some() {
                    "repository"
                } else {
                    "project directory"
                }
            );
        }

        Ok(())
    }

    /// Resolves an absolute path that may not exist. Existing components are
    /// cheaply inspected for symlinks; after the first missing component, the
    /// suffix is processed lexically without further filesystem access. If `..`
    /// returns to the existing prefix, filesystem inspection resumes.
    ///
    /// Resolving symlinks before applying `..` is important: `link/..` means
    /// "parent of the link target", which lexical normalization would get wrong.
    fn soft_canonicalize(path: &Path) -> Result<PathBuf> {
        let mut symlinks_followed = 0;
        let (resolved, _) = Self::soft_canonicalize_inner(path, &mut symlinks_followed)?;
        Ok(resolved)
    }

    /// Returns the resolved path and the number of unresolved trailing
    /// components. Keeping the depth lets `missing/..` return to the known
    /// existing prefix without making redundant filesystem calls.
    fn soft_canonicalize_inner(
        path: &Path,
        symlinks_followed: &mut usize,
    ) -> Result<(PathBuf, usize)> {
        use std::path::Component;

        const MAX_SYMLINKS: usize = 40;

        let mut resolved = PathBuf::new();
        let mut unresolved_depth: usize = 0;

        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => resolved.push(component),
                Component::CurDir => {}
                Component::ParentDir => {
                    resolved.pop();
                    unresolved_depth = unresolved_depth.saturating_sub(1);
                }
                Component::Normal(name) if unresolved_depth > 0 => {
                    resolved.push(name);
                    unresolved_depth += 1;
                }
                Component::Normal(name) => {
                    let candidate = resolved.join(name);

                    match std::fs::symlink_metadata(&candidate) {
                        Ok(metadata) if metadata.file_type().is_symlink() => {
                            *symlinks_followed += 1;
                            if *symlinks_followed > MAX_SYMLINKS {
                                bail!(
                                    "Too many levels of symbolic links while resolving {}",
                                    candidate.display()
                                );
                            }

                            // The metadata lookup already established that this
                            // is a symlink. Reading and resolving its target
                            // directly avoids a redundant full canonicalize.
                            let target = match std::fs::read_link(&candidate) {
                                Ok(target) => target,
                                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                    // The link disappeared between the metadata
                                    // lookup and read_link; treat it as the first
                                    // missing component.
                                    resolved.push(name);
                                    unresolved_depth = 1;
                                    continue;
                                }
                                Err(error) => {
                                    return Err(error).into_diagnostic().wrap_err_with(|| {
                                        format!(
                                            "Failed to read symbolic link {}",
                                            candidate.display()
                                        )
                                    });
                                }
                            };
                            let target = if target.is_absolute() {
                                target
                            } else {
                                resolved.join(target)
                            };
                            (resolved, unresolved_depth) =
                                Self::soft_canonicalize_inner(&target, symlinks_followed)?;
                        }
                        Ok(_) => resolved.push(name),
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                            ) =>
                        {
                            resolved.push(name);
                            unresolved_depth = 1;
                        }
                        Err(error) => {
                            return Err(error).into_diagnostic().wrap_err_with(|| {
                                format!("Failed to inspect path component {}", candidate.display())
                            });
                        }
                    }
                }
            }
        }

        Ok((resolved, unresolved_depth))
    }

    /// Resolves an import path relative to base_path or git_root.
    fn resolve_import_path(
        import: &str,
        base_path: &Path,
        git_root: Option<&Path>,
        input_sources: &BTreeMap<String, PathBuf>,
    ) -> Result<Option<PathBuf>> {
        let containing_source = Self::containing_input_source(base_path, input_sources);
        let (resolved, security_root, security_git_root) = if import.starts_with('/') {
            if let Some((_, root)) = containing_source {
                (root.join(import.strip_prefix('/').unwrap()), root, None)
            } else if let Some(root) = git_root {
                (root.join(import.strip_prefix('/').unwrap()), root, git_root)
            } else {
                bail!(
                    "Absolute import path '{}' requires a git repository. Use relative paths (e.g., './' or '../') instead.",
                    import
                );
            }
        } else if Self::is_file_import(import) {
            let security_root = containing_source
                .map(|(_, root)| root)
                .unwrap_or_else(|| git_root.unwrap_or(base_path));
            (
                base_path.join(import),
                security_root,
                containing_source.is_none().then_some(git_root).flatten(),
            )
        } else {
            let (input_name, subpath) = import.split_once('/').unwrap_or((import, ""));
            let Some(root) = input_sources.get(input_name) else {
                return Ok(None);
            };
            (root.join(subpath), root.as_path(), None)
        };

        // Security check
        Self::validate_within_root(&resolved, security_root, import, security_git_root)?;

        Ok(Some(resolved))
    }

    /// Recursively collects all import files starting from the given imports list.
    ///
    /// This method traverses the import graph depth-first, collecting all `devenv.yaml`
    /// files that need to be loaded. It handles circular imports by tracking visited
    /// files and enforces a maximum recursion depth.
    ///
    /// # Arguments
    /// * `imports` - List of import paths (directories) to process
    /// * `base_path` - The base directory for resolving relative import paths
    /// * `roots` - Git and locked-input roots used for resolution and security checks
    /// * `yaml_files` - Accumulator for collecting YAML file paths in load order
    /// * `dir_only_imports` - Accumulator for imported directories without a
    ///   `devenv.yaml`, and directly imported Nix files. There's nothing to
    ///   merge or recurse into, but each module still needs to reach the final
    ///   imports list.
    /// * `visited` - Set of canonical paths already visited (prevents circular imports)
    /// * `depth` - Current recursion depth (prevents stack overflow)
    ///
    /// # Returns
    /// Ok(()) if all imports were successfully collected
    ///
    /// # Errors
    /// Returns an error if:
    /// - Maximum import depth is exceeded
    /// - Path traversal is detected (import escapes git repository or base directory)
    /// - Import file cannot be read or parsed
    /// - Import path cannot be canonicalized
    fn collect_import_files(
        imports: &[String],
        base_path: &Path,
        roots: ImportRoots<'_>,
        yaml_files: &mut Vec<PathBuf>,
        dir_only_imports: &mut Vec<PathBuf>,
        visited: &mut HashSet<PathBuf>,
        depth: usize,
    ) -> Result<()> {
        const MAX_IMPORT_DEPTH: usize = 100;

        if depth > MAX_IMPORT_DEPTH {
            bail!(
                "Maximum import depth ({}) exceeded. Check for excessively nested imports.",
                MAX_IMPORT_DEPTH
            );
        }

        for import in imports {
            // Resolve and validate the import path
            let Some(import_path) =
                Self::resolve_import_path(import, base_path, roots.git_root, roots.input_sources)?
            else {
                // Input-style imports are resolved in a second pass after the
                // backend materializes their locked sources.
                continue;
            };

            if import_path.is_dir() {
                let yaml_path = import_path.join(YAML_CONFIG);

                if yaml_path.exists() {
                    let canonical_path =
                        yaml_path
                            .canonicalize()
                            .into_diagnostic()
                            .wrap_err_with(|| {
                                format!(
                                    "Failed to canonicalize import path: {}",
                                    yaml_path.display()
                                )
                            })?;

                    // Skip if already visited (circular import prevention)
                    if visited.contains(&canonical_path) {
                        continue;
                    }
                    visited.insert(canonical_path.clone());
                    yaml_files.push(yaml_path.clone());

                    // Load this config to get its imports
                    let mut temp_loader = SchematicLoader::<Config>::new();
                    temp_loader
                        .file_optional(&yaml_path)
                        .into_diagnostic()
                        .wrap_err_with(|| {
                            format!("Failed to load configuration file: {}", yaml_path.display())
                        })?;
                    let temp_result = temp_loader.load().into_diagnostic().wrap_err_with(|| {
                        format!(
                            "Failed to parse configuration from: {}",
                            yaml_path.display()
                        )
                    })?;

                    // Recursively collect imports from this config
                    // Note: base path is now the directory containing the imported devenv.yaml
                    Self::collect_import_files(
                        &temp_result.config.imports,
                        &import_path,
                        roots,
                        yaml_files,
                        dir_only_imports,
                        visited,
                        depth + 1,
                    )?;
                } else {
                    // No devenv.yaml here, so there's nothing to merge or recurse
                    // into. Still preserve the directory itself, no matter how
                    // deep the import chain is, so its devenv.nix gets loaded.
                    let canonical_dir = import_path
                        .canonicalize()
                        .into_diagnostic()
                        .wrap_err_with(|| {
                            format!(
                                "Failed to canonicalize import path: {}",
                                import_path.display()
                            )
                        })?;

                    if visited.insert(canonical_dir) {
                        dir_only_imports.push(import_path.clone());
                    }
                }
            } else if import_path.is_file() {
                // A transitive `./module.nix` import has no YAML to merge, but
                // it still needs to reach the final Nix module list.
                let canonical_file =
                    import_path
                        .canonicalize()
                        .into_diagnostic()
                        .wrap_err_with(|| {
                            format!(
                                "Failed to canonicalize import path: {}",
                                import_path.display()
                            )
                        })?;
                if visited.insert(canonical_file) {
                    dir_only_imports.push(import_path);
                }
            }
        }

        Ok(())
    }

    pub fn write(&self) -> Result<()> {
        let root_dir = std::env::current_dir()
            .into_diagnostic()
            .wrap_err("Failed to get current directory")?;
        self.write_to(&root_dir)
    }

    fn write_to(&self, root_dir: &Path) -> Result<()> {
        let yaml = serde_norway::to_string(&self)
            .into_diagnostic()
            .wrap_err("Failed to serialize config to YAML")?;
        let content = format!(
            "# yaml-language-server: $schema=https://devenv.sh/devenv.schema.json\n{}",
            yaml
        );
        std::fs::write(root_dir.join(YAML_CONFIG), content)
            .into_diagnostic()
            .wrap_err("Failed to write devenv.yaml")?;
        Ok(())
    }

    /// Edit only this file's input, preserving surrounding YAML presentation.
    /// Resolve follows against the loaded configuration, but never write merged
    /// imports or local overrides back into the project's file. Unsupported edits
    /// fail before writing rather than falling back to a lossy rewrite.
    pub fn add_input_to_file(
        &self,
        root_dir: &Path,
        name: &str,
        url: &str,
        follows: &[String],
    ) -> Result<()> {
        let mut resolved = Config {
            inputs: self.inputs.clone(),
            ..Default::default()
        };
        resolved.add_input(name, url, follows)?;
        let input = &resolved.inputs[name];
        let path = root_dir.join(YAML_CONFIG);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                "# yaml-language-server: $schema=https://devenv.sh/devenv.schema.json\n".to_string()
            }
            Err(error) => {
                return Err(error)
                    .into_diagnostic()
                    .wrap_err_with(|| format!("Failed to read {}", path.display()));
            }
        };

        let mut expected: serde_norway::Value = serde_norway::from_str(&text)
            .into_diagnostic()
            .wrap_err("Failed to parse devenv.yaml")?;
        if expected.is_null() {
            expected = serde_norway::Value::Mapping(Default::default());
        }
        let inputs = expected
            .as_mapping_mut()
            .ok_or_else(|| miette::miette!("devenv.yaml must contain a YAML mapping"))?
            .entry("inputs".into())
            .or_insert(serde_norway::Value::Null);
        if inputs.is_null() {
            *inputs = serde_norway::Value::Mapping(Default::default());
        }
        inputs
            .as_mapping_mut()
            .ok_or_else(|| miette::miette!("devenv.yaml inputs must be a YAML mapping"))?
            .insert(
                name.into(),
                serde_norway::to_value(input).into_diagnostic()?,
            );

        // Keep the whole stream: comments and directives can live outside the
        // document node itself.
        let file: yaml_edit::YamlFile = text
            .parse()
            .into_diagnostic()
            .wrap_err("Failed to parse devenv.yaml for editing")?;
        let document = file.ensure_document();
        if document.get_mapping("inputs").is_none() {
            let inputs = if document
                .as_mapping()
                .is_some_and(|mapping| mapping.is_flow_style())
            {
                yaml_edit::Mapping::new_flow()
            } else {
                yaml_edit::Mapping::new_pending_block()
            };
            document.set("inputs", inputs);
        }
        let inputs = document
            .get_mapping("inputs")
            .ok_or_else(|| miette::miette!("Cannot edit devenv.yaml inputs in place"))?;
        // A nested block mapping is not valid inside a flow mapping. JSON gives
        // us a properly escaped flow-style fragment without hand-rendering YAML.
        let fragment = if inputs.is_flow_style() {
            serde_json::to_string(input).into_diagnostic()?
        } else {
            serde_norway::to_string(input).into_diagnostic()?
        };
        let fragment: yaml_edit::Document = fragment.parse().into_diagnostic()?;
        let mapping = fragment
            .as_mapping()
            .ok_or_else(|| miette::miette!("Serialized input must be a YAML mapping"))?;
        inputs.set(name, mapping);

        let edited = file.to_string();
        let actual: serde_norway::Value =
            serde_norway::from_str(&edited).into_diagnostic().wrap_err(
                "Cannot edit devenv.yaml without invalidating its YAML; file was not changed",
            )?;
        if actual != expected {
            bail!("Cannot edit devenv.yaml without changing other values; file was not changed");
        }
        std::fs::write(&path, edited)
            .into_diagnostic()
            .wrap_err("Failed to write devenv.yaml")
    }

    /// Add a new input, overwriting any existing input with the same name.
    pub fn add_input(&mut self, name: &str, url: &str, follows: &[String]) -> Result<()> {
        // A set of inputs built from the follows list.
        let mut inputs = BTreeMap::new();

        // Resolve the follows to top-level inputs.
        // We assume that nixpkgs is always available.
        for follow in follows {
            if self.inputs.contains_key(follow) || follow == "nixpkgs" {
                let input = Input {
                    follows: Some(follow.to_string()),
                    ..Default::default()
                };
                inputs.insert(follow.to_string(), input);
            } else {
                return Err(miette::miette!(
                    "Input {follow} does not exist so it can't be followed."
                ));
            }
        }

        let input = Input {
            url: Some(url.to_string()),
            inputs,
            ..Default::default()
        };
        self.inputs.insert(name.to_string(), input);
        Ok(())
    }

    /// Override the URL of an existing input.
    pub fn override_input_url(&mut self, name: &str, url: &str) -> Result<()> {
        if let Some(input) = self.inputs.get_mut(name) {
            input.url = Some(url.to_string());
            Ok(())
        } else if name == "nixpkgs" || name == "devenv" {
            self.add_input(name, url, &[])
        } else {
            Err(miette::miette!(
                "Input {name} does not exist so it can't be overridden."
            ))
        }
    }

    /// Returns the merged nixpkgs configuration for a given system.
    ///
    /// Layers (lowest to highest priority):
    /// 1. Deprecated top-level fields (`allow_unfree`, etc.).
    /// 2. `nixpkgs.<field>`.
    /// 3. `nixpkgs.per_platform.<system>.<field>`.
    ///
    /// Merging uses schematic's `#[setting(merge)]` strategies declared on
    /// `NixpkgsConfig` — same policy as the import-time merge in
    /// `SchematicLoader`. `Vec` fields accumulate via `append_vec`, scalars use
    /// `replace`. No special platform-only semantics.
    pub fn nixpkgs_config(&self, system: &str) -> NixpkgsConfig {
        use schematic::{Config as _, PartialConfig as _};

        // Layer 1: deprecated top-level fields.
        #[allow(deprecated)]
        let mut partial = PartialNixpkgsConfig {
            allow_unfree: Some(self.allow_unfree),
            allow_unsupported_system: Some(self.allow_unsupported_system),
            allow_broken: Some(self.allow_broken),
            permitted_insecure_packages: Some(self.permitted_insecure_packages.clone()),
            ..Default::default()
        };

        if let Some(nixpkgs) = &self.nixpkgs {
            // Layer 2: `nixpkgs.<field>`.
            partial
                .merge(&(), nixpkgs_to_partial(&nixpkgs.config_))
                .expect("merge base nixpkgs config");
            // Layer 3: `nixpkgs.per_platform.<system>.<field>`.
            if let Some(platform) = nixpkgs.per_platform.get(system) {
                partial
                    .merge(&(), nixpkgs_to_partial(platform))
                    .expect("merge per-platform nixpkgs config");
            }
        }

        NixpkgsConfig::from_partial(
            partial
                .finalize(&())
                .expect("finalize nixpkgs partial config"),
        )
    }
}

/// Project a [`NixpkgsConfig`] into its schematic Partial form so it can be
/// merged via [`schematic::PartialConfig::merge`].
fn nixpkgs_to_partial(c: &NixpkgsConfig) -> PartialNixpkgsConfig {
    // Destructure so adding a field forces an update here.
    let NixpkgsConfig {
        allow_unfree,
        allow_unsupported_system,
        allow_broken,
        allow_non_source,
        cuda_support,
        cuda_capabilities,
        rocm_support,
        permitted_insecure_packages,
        permitted_unfree_packages,
        allowlisted_licenses,
        blocklisted_licenses,
        android_sdk,
    } = c.clone();
    PartialNixpkgsConfig {
        allow_unfree: Some(allow_unfree),
        allow_unsupported_system: Some(allow_unsupported_system),
        allow_broken: Some(allow_broken),
        allow_non_source: Some(allow_non_source),
        cuda_support: Some(cuda_support),
        cuda_capabilities: Some(cuda_capabilities),
        rocm_support: Some(rocm_support),
        permitted_insecure_packages: Some(permitted_insecure_packages),
        permitted_unfree_packages: Some(permitted_unfree_packages),
        allowlisted_licenses: Some(allowlisted_licenses),
        blocklisted_licenses: Some(blocklisted_licenses),
        android_sdk: android_sdk.map(|sdk| PartialAndroidSdkConfig {
            accept_license: Some(sdk.accept_license),
        }),
    }
}

// Clap helpers

fn true_default() -> bool {
    true
}

fn false_default() -> bool {
    false
}
fn is_true(b: &bool) -> bool {
    *b
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_default<T: Default + PartialEq>(t: &T) -> bool {
    t == &T::default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn invalid_flake_input_from_input_with_url_and_follows() {
        let input = Input {
            url: Some("github:NixOS/nixpkgs".to_string()),
            follows: Some("nixpkgs".to_string()),
            ..Default::default()
        };
        let result = FlakeInput::try_from(&input);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), FlakeInputError::UrlAndFollowsBothSet);
    }

    #[test]
    fn add_input() {
        let mut config = Config::default();
        config
            .add_input("nixpkgs", "github:NixOS/nixpkgs/nixpkgs-unstable", &[])
            .expect("Failed to add input");
        assert_eq!(config.inputs.len(), 1);
        assert_eq!(
            config.inputs["nixpkgs"].url,
            Some("github:NixOS/nixpkgs/nixpkgs-unstable".to_string())
        );
        assert!(config.inputs["nixpkgs"].flake);
    }

    #[test]
    fn add_input_with_follows() {
        let mut config = Config::default();
        config
            .add_input("other", "github:org/repo", &[])
            .expect("Failed to add input");
        config
            .add_input(
                "input-with-follows",
                "github:org/repo",
                &["nixpkgs".to_string(), "other".to_string()],
            )
            .expect("Failed to add input with follows");
        assert_eq!(config.inputs.len(), 2);
        let input = &config.inputs["input-with-follows"];
        assert_eq!(input.inputs.len(), 2);
    }

    #[test]
    fn add_input_with_missing_follows() {
        let mut config = Config::default();
        let result = config.add_input(
            "input-with-follows",
            "github:org/repo",
            &["other".to_string()],
        );
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .contains("Input other does not exist so it can't be followed."),
            "unexpected error: {err}"
        );
    }

    fn add_input_in_file(yaml: Option<&str>, name: &str, follows: &[String]) -> String {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(YAML_CONFIG);
        if let Some(yaml) = yaml {
            fs::write(&path, yaml).unwrap();
        }
        Config::load_from(directory.path())
            .unwrap()
            .add_input_to_file(directory.path(), name, "github:org/new", follows)
            .unwrap();
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn add_input_to_file_preserves_comments_and_order() {
        let yaml = "# header\nallow_unfree: true\ninputs:\n  # existing input\n  old:\n    url: 'github:org/old' # inline\n# imports note\nimports: []\n";
        let written = add_input_in_file(Some(yaml), "new", &["nixpkgs".into()]);
        assert_eq!(
            written,
            yaml.replace(
                "# imports note",
                "  new:\n    url: github:org/new\n    inputs:\n      nixpkgs:\n        follows: nixpkgs\n# imports note"
            )
        );
    }

    #[test]
    fn add_input_to_file_replaces_an_existing_input_in_place() {
        let yaml = "inputs:\n  # old input\n  old:\n    url: github:org/old\n    inputs:\n      nixpkgs:\n        follows: nixpkgs\n  # sibling\n  sibling:\n    url: 'github:org/sibling' # keep\n";
        assert_eq!(
            add_input_in_file(Some(yaml), "old", &[]),
            yaml.replace(
                "    url: github:org/old\n    inputs:\n      nixpkgs:\n        follows: nixpkgs\n",
                "    url: github:org/new\n"
            )
        );
    }

    #[test]
    fn add_input_to_file_edits_flow_mappings() {
        let yaml = "# header\ninputs: {old: {url: 'github:org/old'}} # inline\n";
        let written = add_input_in_file(Some(yaml), "new", &["nixpkgs".into()]);
        assert!(written.starts_with("# header\ninputs: {old: {url: 'github:org/old'}, "));
        assert!(written.ends_with("} # inline\n"));
        let config = load_yaml(&written);
        assert_eq!(config.inputs.len(), 2);
        assert_eq!(
            config.inputs["new"].inputs["nixpkgs"].follows.as_deref(),
            Some("nixpkgs")
        );
    }

    #[test]
    fn add_input_to_file_handles_escaped_keys_and_document_markers() {
        let yaml =
            "# header\n---\n\"inpu\\u0074s\":\n  old:\n    url: github:org/old\n...\n# footer\n";
        let written = add_input_in_file(Some(yaml), "new", &[]);
        assert_eq!(
            written,
            yaml.replace("...", "  new:\n    url: github:org/new\n...")
        );
    }

    #[test]
    fn add_input_to_file_initializes_missing_or_empty_inputs() {
        for yaml in [
            "",
            "# header\n",
            "# header\ninputs:\n",
            "# header\ninputs: null\n",
            "# header\ninputs: {}\n",
            "# header\nallow_unfree: true\n\n\n",
            "{allow_unfree: true}\n",
            "{inputs: null}\n",
        ] {
            let written = add_input_in_file(Some(yaml), "new", &[]);
            if yaml.starts_with("# header") {
                assert!(written.starts_with("# header\n"));
            }
            if yaml.ends_with("\n\n\n") {
                assert!(written.contains("\n\n\n"));
            }
            assert_eq!(
                load_yaml(&written).inputs["new"].url.as_deref(),
                Some("github:org/new")
            );
        }
        let written = add_input_in_file(None, "new", &[]);
        assert!(
            written.starts_with(
                "# yaml-language-server: $schema=https://devenv.sh/devenv.schema.json\n"
            )
        );
        assert_eq!(
            load_yaml(&written).inputs["new"].url.as_deref(),
            Some("github:org/new")
        );
    }

    #[test]
    fn add_input_to_file_preserves_existing_line_endings() {
        for yaml in [
            "# header\r\ninputs:\r\n  old:\r\n    url: github:org/old\r\n",
            "# header\r\ninputs:\n  old:\n    url: github:org/old\n",
        ] {
            assert!(add_input_in_file(Some(yaml), "new", &[]).starts_with(yaml));
        }
    }

    #[test]
    fn add_input_to_file_escapes_names_and_urls() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(YAML_CONFIG);
        let name = "new: input\nquoted";
        let url = "path:/tmp/a: b # literal";
        for yaml in ["inputs: {}\n", "inputs:\n  old:\n    url: github:org/old\n"] {
            fs::write(&path, yaml).unwrap();
            Config::load_from(directory.path())
                .unwrap()
                .add_input_to_file(directory.path(), name, url, &[])
                .unwrap();
            let written = fs::read_to_string(&path).unwrap();
            assert_eq!(load_yaml(&written).inputs[name].url.as_deref(), Some(url));
        }
    }

    #[test]
    fn add_input_to_file_does_not_write_merged_inputs_or_settings() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let yaml = "# root\ninputs:\n  old:\n    url: github:org/old\nimports:\n  - ./sub\n";
        fs::write(root.join(YAML_CONFIG), yaml).unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(
            root.join("sub").join(YAML_CONFIG),
            "inputs:\n  imported:\n    url: github:org/imported\n",
        )
        .unwrap();
        fs::write(root.join(YAML_LOCAL_CONFIG), "allow_unfree: true\ninputs:\n  local:\n    url: github:org/local\n  old:\n    url: github:org/override\n").unwrap();
        Config::load_from(root)
            .unwrap()
            .add_input_to_file(
                root,
                "new",
                "github:org/new",
                &["imported".into(), "local".into()],
            )
            .unwrap();
        assert_eq!(
            fs::read_to_string(root.join(YAML_CONFIG)).unwrap(),
            yaml.replace("imports:", "  new:\n    url: github:org/new\n    inputs:\n      imported:\n        follows: imported\n      local:\n        follows: local\nimports:")
        );
    }

    #[test]
    fn add_input_to_file_leaves_file_unchanged_on_errors() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let path = root.join(YAML_CONFIG);
        for yaml in [
            "inputs:\n  old: &base\n    url: github:org/old\n  sibling: *base\n",
            "inputs: [not, a, mapping]\n",
            "inputs: {\n",
            "---\ninputs: {}\n---\ninputs: {}\n",
        ] {
            fs::write(&path, yaml).unwrap();
            assert!(
                Config::default()
                    .add_input_to_file(root, "old", "github:org/new", &[])
                    .is_err()
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), yaml);
        }
        let yaml = "# header\ninputs: {}\n";
        fs::write(&path, yaml).unwrap();
        assert!(
            Config::default()
                .add_input_to_file(root, "new", "github:org/new", &["missing".into()])
                .is_err()
        );
        assert_eq!(fs::read_to_string(path).unwrap(), yaml);
    }

    #[test]
    fn project_history_can_be_overridden_locally() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            Config::load_from(directory.path()).unwrap().project_history,
            None
        );
        std::fs::write(
            directory.path().join("devenv.yaml"),
            "project_history: true\n",
        )
        .unwrap();
        assert_eq!(
            Config::load_from(directory.path()).unwrap().project_history,
            Some(true)
        );
        std::fs::write(
            directory.path().join("devenv.local.yaml"),
            "project_history: false\n",
        )
        .unwrap();
        assert_eq!(
            Config::load_from(directory.path()).unwrap().project_history,
            Some(false)
        );
    }

    #[test]
    fn project_prompt_prefix_can_be_overridden_locally() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("devenv.yaml"),
            "prompt_prefix: false\n",
        )
        .unwrap();
        assert_eq!(
            Config::load_from(directory.path()).unwrap().prompt_prefix,
            Some(false)
        );
        std::fs::write(
            directory.path().join("devenv.local.yaml"),
            "prompt_prefix: true\n",
        )
        .unwrap();
        assert_eq!(
            Config::load_from(directory.path()).unwrap().prompt_prefix,
            Some(true)
        );
    }

    #[test]
    fn override_input_url() {
        let mut config = Config::default();
        config
            .add_input("nixpkgs", "github:NixOS/nixpkgs/nixpkgs-unstable", &[])
            .expect("Failed to add input");
        assert_eq!(
            config.inputs["nixpkgs"].url,
            Some("github:NixOS/nixpkgs/nixpkgs-unstable".to_string())
        );
        config
            .override_input_url("nixpkgs", "github:NixOS/nixpkgs/nixos-24.11")
            .expect("Failed to override input URL");
        assert_eq!(
            config.inputs["nixpkgs"].url,
            Some("github:NixOS/nixpkgs/nixos-24.11".to_string())
        );
    }

    #[test]
    fn preserve_options_on_override_input_url() {
        let mut config = Config {
            inputs: BTreeMap::from_iter(vec![(
                "non-flake".to_string(),
                Input {
                    url: Some("path:some-path".to_string()),
                    flake: false,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        config
            .override_input_url("non-flake", "path:some-other-path")
            .expect("Failed to override input URL");
        assert!(!config.inputs["non-flake"].flake);
        assert_eq!(
            config.inputs["non-flake"].url,
            Some("path:some-other-path".to_string())
        );
    }

    #[test]
    fn default_config_serializes_to_empty_yaml() {
        let config = Config::default();
        let yaml = serde_norway::to_string(&config).expect("Failed to serialize config");
        assert_eq!(
            yaml.trim(),
            "{}",
            "Default config should serialize to empty YAML"
        );
    }

    #[test]
    fn profile_field_none_by_default() {
        let config = Config::default();
        assert_eq!(config.profile, None);
    }

    #[test]
    fn profile_field_serializes() {
        let config = Config {
            profile: Some("production".to_string()),
            ..Default::default()
        };

        let yaml = serde_norway::to_string(&config).expect("Failed to serialize config");
        assert!(yaml.contains("profile: production"));
    }

    #[test]
    fn profile_field_not_serialized_when_none() {
        let config = Config::default();
        let yaml = serde_norway::to_string(&config).expect("Failed to serialize config");
        assert!(!yaml.contains("profile"));
    }

    #[test]
    fn profile_field_respects_replace_merge_strategy() {
        let config1 = Config {
            profile: Some("base".to_string()),
            ..Default::default()
        };

        let config2 = Config {
            profile: Some("override".to_string()),
            ..Default::default()
        };

        // Simulating what schematic would do with replace merge strategy:
        // The second value should override the first
        let merged_profile = config2.profile.or(config1.profile);
        assert_eq!(merged_profile, Some("override".to_string()));
    }

    #[test]
    fn locked_input_source_composes_remote_yaml_graph() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let project = temp_dir.path().join("project");
        let shared = temp_dir.path().join("shared");
        let backend = shared.join("profiles/backend");
        let nested = backend.join("nested");
        fs::create_dir_all(&project).expect("Failed to create project");
        fs::create_dir_all(&nested).expect("Failed to create nested remote config");
        fs::create_dir_all(backend.join("dependency")).expect("Failed to create path input");

        fs::write(
            project.join("devenv.yaml"),
            r#"
inputs:
  shared:
    url: github:example/shared
    flake: false
  nixpkgs:
    url: github:NixOS/nixpkgs/root
imports:
  - shared/profiles/backend
strict_ports: false
"#,
        )
        .expect("Failed to write project config");
        fs::write(
            backend.join("devenv.yaml"),
            r#"
inputs:
  nixpkgs:
    url: github:NixOS/nixpkgs/imported
  tool:
    url: github:example/tool
  local-dependency:
    url: path:./dependency
    flake: false
imports:
  - ./nested
  - ./extra.nix
reload: false
"#,
        )
        .expect("Failed to write remote config");
        fs::write(backend.join("devenv.nix"), "{ }").expect("Failed to write remote module");
        fs::write(backend.join("extra.nix"), "{ }").expect("Failed to write remote Nix import");
        fs::write(
            nested.join("devenv.yaml"),
            "inputs:\n  nested-tool:\n    url: github:example/nested-tool\n",
        )
        .expect("Failed to write nested config");
        fs::write(nested.join("devenv.nix"), "{ }").expect("Failed to write nested module");

        let shared = shared
            .canonicalize()
            .expect("Failed to canonicalize input source");
        let input_sources = BTreeMap::from([("shared".to_string(), shared)]);
        let config = ConfigLoader::new(&project)
            .with_input_sources(&input_sources)
            .load()
            .expect("Failed to compose locked input config");

        assert!(config.inputs.contains_key("tool"));
        assert!(config.inputs.contains_key("nested-tool"));
        assert_eq!(
            config.inputs["nixpkgs"].url.as_deref(),
            Some("github:NixOS/nixpkgs/root"),
            "the root project must retain precedence over imported inputs"
        );
        assert_eq!(
            config.inputs["local-dependency"].url,
            Some(format!(
                "path:{}",
                backend
                    .join("dependency")
                    .canonicalize()
                    .expect("Failed to canonicalize path input")
                    .display()
            ))
        );
        assert_eq!(config.reload, Some(false));
        assert_eq!(config.strict_ports, Some(false));
        assert!(
            config
                .imports
                .contains(&"shared/profiles/backend".to_string())
        );
        assert!(
            config
                .imports
                .contains(&"shared/profiles/backend/nested".to_string())
        );
        assert!(
            config
                .imports
                .contains(&"shared/profiles/backend/extra.nix".to_string())
        );
    }

    #[test]
    fn locked_input_source_rejects_import_escape() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let project = temp_dir.path().join("project");
        let shared = temp_dir.path().join("shared");
        let profile = shared.join("profiles/backend");
        fs::create_dir_all(&project).expect("Failed to create project");
        fs::create_dir_all(&profile).expect("Failed to create remote config");
        fs::write(
            project.join("devenv.yaml"),
            "inputs:\n  shared:\n    url: github:example/shared\nimports:\n  - shared/profiles/backend\n",
        )
        .expect("Failed to write project config");
        fs::write(
            profile.join("devenv.yaml"),
            "imports:\n  - ../../../outside\n",
        )
        .expect("Failed to write remote config");

        let input_sources = BTreeMap::from([(
            "shared".to_string(),
            shared
                .canonicalize()
                .expect("Failed to canonicalize input source"),
        )]);
        let error = ConfigLoader::new(&project)
            .with_input_sources(&input_sources)
            .load()
            .expect_err("an imported config must not escape its locked source");
        assert!(
            error.to_string().contains("resolves outside"),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn input_import_names_only_returns_declared_input_targets() {
        let config = Config {
            inputs: BTreeMap::from([("shared".to_string(), Input::default())]),
            imports: vec![
                "./local".to_string(),
                "path:/absolute/local".to_string(),
                "missing/profile".to_string(),
                "shared/profile".to_string(),
                "shared/other".to_string(),
            ],
            ..Default::default()
        };

        assert_eq!(
            config.input_import_names(),
            BTreeSet::from(["shared".to_string()])
        );
    }

    #[test]
    fn strict_ports_field_none_by_default() {
        let config = Config::default();
        assert_eq!(config.strict_ports, None);
    }

    #[test]
    fn strict_ports_field_serializes_as_snake_case() {
        let config = Config {
            strict_ports: Some(true),
            ..Default::default()
        };

        let yaml = serde_norway::to_string(&config).expect("Failed to serialize config");
        assert!(yaml.contains("strict_ports: true"));
    }

    #[test]
    fn strict_ports_field_not_serialized_when_none() {
        let config = Config::default();
        let yaml = serde_norway::to_string(&config).expect("Failed to serialize config");
        assert!(!yaml.contains("strict_ports"));
    }

    #[test]
    fn strict_ports_field_respects_replace_merge_strategy() {
        let config1 = Config {
            strict_ports: Some(false),
            ..Default::default()
        };

        let config2 = Config {
            strict_ports: Some(true),
            ..Default::default()
        };

        let merged_strict_ports = config2.strict_ports.or(config1.strict_ports);
        assert_eq!(merged_strict_ports, Some(true));
    }

    #[test]
    fn relative_path_url_resolved_from_correct_config_directory() {
        // Test that when a base config and imported config both define inputs
        // with relative path URLs like "path:.", each is resolved relative
        // to its own config directory, not confused with other directories.
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let base_path = temp_dir.path();

        // Create subdirectory for import
        let subdir = base_path.join("subproject");
        fs::create_dir(&subdir).expect("Failed to create subdir");

        // Base config defines an input with path:.
        let base_config = r#"
inputs:
  base-local:
    url: path:.?dir=some-dir
imports:
  - ./subproject
"#;
        fs::write(base_path.join("devenv.yaml"), base_config).expect("Failed to write base config");

        // Subproject config defines a different input with path:.
        // This should resolve to ./subproject, not confuse with base path
        let sub_config = r#"
inputs:
  sub-local:
    url: path:.
"#;
        fs::write(subdir.join("devenv.yaml"), sub_config).expect("Failed to write sub config");

        // Load the merged config
        let config = Config::load_from(base_path).expect("Failed to load config");

        // Verify the base-local input is resolved to "." (relative to base_path)
        let base_input = config
            .inputs
            .get("base-local")
            .expect("base-local not found");
        assert_eq!(
            base_input.url,
            Some("path:.?dir=some-dir".to_string()),
            "base-local should be normalized to path:. relative to base path"
        );

        // Verify sub-local is resolved to "./subproject" (relative to base_path)
        let sub_input = config.inputs.get("sub-local").expect("sub-local not found");
        assert_eq!(
            sub_input.url,
            Some("path:subproject".to_string()),
            "sub-local should be normalized to path:subproject relative to base path"
        );
    }

    #[test]
    fn absolute_path_outside_project_preserved() {
        // Test that absolute paths pointing outside the project directory
        // are preserved as absolute paths (not converted to relative paths).
        // This is necessary for lazy-trees mode in Nix.
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let base_path = temp_dir.path();

        // Create the project directory
        let project_dir = base_path.join("project");
        fs::create_dir(&project_dir).expect("Failed to create project dir");

        // Create an external directory (sibling, not inside project)
        let external_dir = base_path.join("external");
        fs::create_dir(&external_dir).expect("Failed to create external dir");

        // Get the absolute path to the external directory
        let external_abs = external_dir
            .canonicalize()
            .expect("Failed to canonicalize external dir");

        // Config with an absolute path to the external directory
        let config_content = format!(
            r#"
inputs:
  external-input:
    url: path:{}
    flake: false
"#,
            external_abs.display()
        );
        fs::write(project_dir.join("devenv.yaml"), &config_content)
            .expect("Failed to write config");

        // Load the config
        let config = Config::load_from(&project_dir).expect("Failed to load config");

        // The absolute path should be preserved (not converted to "../external")
        let input = config
            .inputs
            .get("external-input")
            .expect("external-input not found");
        let url = input.url.as_ref().expect("URL should be set");

        // Should still be an absolute path, not a relative one
        assert!(
            url.starts_with("path:/"),
            "Absolute path outside project should be preserved as absolute, got: {}",
            url
        );
        assert!(
            !url.contains("../"),
            "Should not be converted to relative path with ../, got: {}",
            url
        );
    }

    #[test]
    fn imported_config_does_not_override_base_inputs() {
        // When a sub project imports a shared config and both define the same
        // input, the sub project's (base) definition should take precedence.
        // Regression test for https://github.com/cachix/devenv/issues/2728
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path();

        // Initialize a git repo so import security checks pass
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(root)
            .output()
            .expect("Failed to git init");

        // Shared config defines nixpkgs with the default URL
        let shared_dir = root.join("shared");
        fs::create_dir(&shared_dir).expect("Failed to create shared dir");
        fs::write(
            shared_dir.join("devenv.yaml"),
            r#"
inputs:
  nixpkgs:
    url: github:cachix/devenv-nixpkgs/rolling
"#,
        )
        .expect("Failed to write shared config");

        // Sub project imports shared and overrides nixpkgs
        let sub_dir = root.join("sub");
        fs::create_dir(&sub_dir).expect("Failed to create sub dir");
        fs::write(
            sub_dir.join("devenv.yaml"),
            r#"
inputs:
  nixpkgs:
    url: github:NixOS/nixpkgs/nixos-25.11

imports:
  - ../shared
"#,
        )
        .expect("Failed to write sub config");

        let config = Config::load_from(&sub_dir).expect("Failed to load config");

        let nixpkgs = config.inputs.get("nixpkgs").expect("nixpkgs not found");
        assert_eq!(
            nixpkgs.url,
            Some("github:NixOS/nixpkgs/nixos-25.11".to_string()),
            "Base config's nixpkgs URL should take precedence over imported config's URL"
        );
    }

    #[test]
    fn target_local_yaml_relative_input_overrides_source_input() {
        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        fs::create_dir(source.path().join("original")).unwrap();
        fs::create_dir(source.path().join("override")).unwrap();
        fs::create_dir(target.path().join("override")).unwrap();
        fs::write(source.path().join("devenv.nix"), "{}").unwrap();
        fs::write(
            source.path().join("devenv.yaml"),
            "inputs:\n  shared:\n    url: path:./original\n    flake: false\n",
        )
        .unwrap();
        fs::write(
            target.path().join("devenv.local.yaml"),
            "inputs:\n  shared:\n    url: path:./override\n    flake: false\n",
        )
        .unwrap();
        let config = ConfigLoader::new(target.path())
            .with_source(ConfigSource::Local(source.path()))
            .load()
            .unwrap();
        assert_eq!(
            config.inputs["shared"].url.as_deref(),
            Some("path:override")
        );
    }

    #[test]
    fn source_local_yaml_imports_are_loaded() {
        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let extra = source.path().join("extra");
        fs::create_dir(&extra).unwrap();
        fs::write(source.path().join("devenv.nix"), "{}").unwrap();
        fs::write(
            source.path().join("devenv.local.yaml"),
            "imports:\n  - ./extra\n",
        )
        .unwrap();
        fs::write(
            extra.join("devenv.yaml"),
            "inputs:\n  extra:\n    url: github:example/extra\n",
        )
        .unwrap();
        fs::write(extra.join("devenv.nix"), "{}").unwrap();
        let config = ConfigLoader::new(target.path())
            .with_source(ConfigSource::Local(source.path()))
            .load()
            .unwrap();
        assert!(
            config.inputs.contains_key("extra"),
            "local YAML import was dropped: {:?}",
            config.imports
        );
    }

    #[test]
    fn source_dir_config_merges_below_project() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path();

        // Out-of-tree source defines two inputs.
        let source = root.join("source");
        fs::create_dir(&source).expect("Failed to create source dir");
        fs::write(
            source.join("devenv.yaml"),
            r#"
inputs:
  nixpkgs:
    url: github:cachix/devenv-nixpkgs/rolling
  extra:
    url: github:owner/extra
"#,
        )
        .expect("Failed to write source config");

        // The project overrides nixpkgs.
        let project = root.join("project");
        fs::create_dir(&project).expect("Failed to create project dir");
        fs::write(
            project.join("devenv.yaml"),
            r#"
inputs:
  nixpkgs:
    url: github:NixOS/nixpkgs/nixos-25.11
"#,
        )
        .expect("Failed to write project config");

        let config = ConfigLoader::new(&project)
            .with_source(ConfigSource::Local(source.as_path()))
            .load()
            .expect("Failed to load config");

        assert_eq!(
            config.inputs.get("nixpkgs").and_then(|i| i.url.clone()),
            Some("github:NixOS/nixpkgs/nixos-25.11".to_string()),
            "project config should override the source's inputs"
        );
        assert_eq!(
            config.inputs.get("extra").and_then(|i| i.url.clone()),
            Some("github:owner/extra".to_string()),
            "source-only inputs should merge in"
        );

        // The source module is imported from its live absolute path.
        let source_import = format!("path:{}", source.canonicalize().unwrap().display());
        assert!(
            config.imports.contains(&source_import),
            "imports should include the source module: {:?}",
            config.imports
        );
    }

    #[test]
    fn source_sibling_import_becomes_absolute() {
        // A source profile importing a shared sibling module: both must load
        // from live absolute paths, independent of the project root.
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let envs = temp_dir.path();

        // Sibling imports need a git root above them to pass security checks.
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(envs)
            .output()
            .expect("Failed to git init");

        let common = envs.join("common");
        fs::create_dir(&common).expect("Failed to create common dir");
        fs::write(
            common.join("devenv.yaml"),
            r#"
inputs:
  shared-input:
    url: github:owner/shared
"#,
        )
        .expect("Failed to write common config");

        let profile = envs.join("profile");
        fs::create_dir(&profile).expect("Failed to create profile dir");
        fs::write(profile.join("devenv.yaml"), "imports:\n  - ../common\n")
            .expect("Failed to write profile config");

        // The bound project lives elsewhere entirely and has no config.
        let project_dir = tempfile::tempdir().expect("Failed to create project dir");

        let config = ConfigLoader::new(project_dir.path())
            .with_source(ConfigSource::Local(profile.as_path()))
            .load()
            .expect("Failed to load config");

        assert!(
            config.inputs.contains_key("shared-input"),
            "inputs from the source's imports should merge in"
        );
        let profile_import = format!("path:{}", profile.canonicalize().unwrap().display());
        let common_import = format!("path:{}", common.canonicalize().unwrap().display());
        assert!(
            config.imports.contains(&profile_import),
            "missing profile import: {:?}",
            config.imports
        );
        assert!(
            config.imports.contains(&common_import),
            "missing common import: {:?}",
            config.imports
        );
    }

    #[test]
    fn explicit_source_root_allows_imports_without_git_metadata() {
        let repository = tempfile::tempdir().expect("Failed to create repository");
        let common = repository.path().join("profiles").join("common");
        let dependency = common.join("dependency");
        let rooted = repository.path().join("rooted");
        let profile = repository.path().join("profiles").join("rails");
        fs::create_dir_all(&dependency).expect("Failed to create common dependency");
        fs::create_dir(&rooted).expect("Failed to create rooted module");
        fs::create_dir_all(&profile).expect("Failed to create profile");
        fs::write(
            common.join("devenv.yaml"),
            "inputs:\n  shared-input:\n    url: path:./dependency\n",
        )
        .expect("Failed to write common config");
        fs::write(rooted.join("devenv.nix"), "{ }\n").expect("Failed to write rooted module");
        fs::write(
            profile.join("devenv.yaml"),
            "imports:\n  - ../common\n  - /rooted\n",
        )
        .expect("Failed to write profile config");

        let project = tempfile::tempdir().expect("Failed to create project");
        let config = ConfigLoader::new(project.path())
            .with_source(ConfigSource::Fetched {
                directory: &profile,
                repository_root: repository.path(),
            })
            .load()
            .expect("Failed to load config");

        let expected_url = format!("path:{}", dependency.canonicalize().unwrap().display());
        assert_eq!(
            config
                .inputs
                .get("shared-input")
                .and_then(|input| input.url.as_deref()),
            Some(expected_url.as_str())
        );
        for imported in [&common, &rooted] {
            let import = format!("path:{}", imported.canonicalize().unwrap().display());
            assert!(config.imports.contains(&import), "missing import {import}");
        }
    }

    #[test]
    fn source_relative_input_becomes_absolute() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let source = temp_dir.path().join("source");
        let dep = source.join("dep");
        fs::create_dir_all(&dep).expect("Failed to create dep dir");
        fs::write(
            source.join("devenv.yaml"),
            "inputs:\n  dep:\n    url: path:./dep\n",
        )
        .expect("Failed to write source config");

        let project_dir = tempfile::tempdir().expect("Failed to create project dir");
        let config = ConfigLoader::new(project_dir.path())
            .with_source(ConfigSource::Local(source.as_path()))
            .load()
            .expect("Failed to load config");

        assert_eq!(
            config.inputs.get("dep").and_then(|i| i.url.clone()),
            Some(format!("path:{}", dep.canonicalize().unwrap().display())),
            "relative source inputs should be rewritten to absolute path: URLs"
        );
    }

    #[test]
    fn source_without_yaml_adds_only_module_import() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let source = temp_dir.path().join("source");
        fs::create_dir(&source).expect("Failed to create source dir");

        let project_dir = tempfile::tempdir().expect("Failed to create project dir");
        let config = ConfigLoader::new(project_dir.path())
            .with_source(ConfigSource::Local(source.as_path()))
            .load()
            .expect("Failed to load config");

        let source_import = format!("path:{}", source.canonicalize().unwrap().display());
        assert_eq!(config.imports, vec![source_import]);
        assert!(config.inputs.is_empty());
    }

    #[test]
    fn sub_import_with_yaml_does_not_duplicate_base_import() {
        // When a sub project imports and has a devenv.yaml (even empty),
        // the base directory should NOT end up in the imports list.
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path();

        std::process::Command::new("git")
            .args(["init"])
            .current_dir(root)
            .output()
            .expect("Failed to git init");

        let sub_dir = root.join("sub");
        fs::create_dir(&sub_dir).expect("Failed to create sub dir");
        fs::write(sub_dir.join("devenv.yaml"), "").expect("Failed to write sub yaml");

        fs::write(
            root.join("devenv.yaml"),
            r#"
imports:
  - ./sub
"#,
        )
        .expect("Failed to write base yaml");

        let config = Config::load_from(root).expect("Failed to load config");

        assert!(
            !config
                .imports
                .iter()
                .any(|i| i == "./" || i == "." || i == "./."),
            "Base directory should not appear in final_imports, got: {:?}",
            config.imports
        );
    }

    #[test]
    fn transitively_imported_dir_without_yaml_is_preserved() {
        // A directory imported by a nested project (not the root project itself)
        // that has no devenv.yaml of its own must still end up in the resolved
        // imports list, so its devenv.nix gets loaded.
        // Regression test: only directories imported directly by the root
        // project's own `imports:` list survived without a devenv.yaml; anything
        // imported transitively (through another project's devenv.yaml) was
        // silently dropped.
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path();

        std::process::Command::new("git")
            .args(["init"])
            .current_dir(root)
            .output()
            .expect("Failed to git init");

        // leaf has only a devenv.nix, no devenv.yaml
        let leaf_dir = root.join("leaf");
        fs::create_dir(&leaf_dir).expect("Failed to create leaf dir");
        fs::write(leaf_dir.join("devenv.nix"), "{ }").expect("Failed to write leaf devenv.nix");

        // mid imports leaf
        let mid_dir = root.join("mid");
        fs::create_dir(&mid_dir).expect("Failed to create mid dir");
        fs::write(
            mid_dir.join("devenv.yaml"),
            r#"
imports:
  - ../leaf
"#,
        )
        .expect("Failed to write mid config");

        // root imports mid
        fs::write(
            root.join("devenv.yaml"),
            r#"
imports:
  - ./mid
"#,
        )
        .expect("Failed to write root config");

        let config = Config::load_from(root).expect("Failed to load config");

        assert!(
            config.imports.iter().any(|i| i == "./leaf"),
            "Transitively imported directory without its own devenv.yaml should still \
             be preserved in the resolved imports list, got: {:?}",
            config.imports
        );
    }

    #[test]
    fn directly_imported_dir_without_yaml_is_preserved() {
        // A directory imported directly by the root project's own `imports:`
        // list must be preserved even when it has no devenv.yaml of its own.
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path();

        std::process::Command::new("git")
            .args(["init"])
            .current_dir(root)
            .output()
            .expect("Failed to git init");

        let leaf_dir = root.join("leaf");
        fs::create_dir(&leaf_dir).expect("Failed to create leaf dir");
        fs::write(leaf_dir.join("devenv.nix"), "{ }").expect("Failed to write leaf devenv.nix");

        fs::write(
            root.join("devenv.yaml"),
            r#"
imports:
  - ./leaf
"#,
        )
        .expect("Failed to write root config");

        let config = Config::load_from(root).expect("Failed to load config");

        assert!(
            config.imports.iter().any(|i| i == "./leaf"),
            "Directly imported directory without its own devenv.yaml should be \
             preserved in the resolved imports list, got: {:?}",
            config.imports
        );
    }

    #[test]
    fn dir_without_yaml_imported_directly_and_transitively_appears_once() {
        // When the same devenv.yaml-less directory is imported both directly by
        // the root project and transitively through another project, it must
        // appear exactly once in the resolved imports list.
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path();

        std::process::Command::new("git")
            .args(["init"])
            .current_dir(root)
            .output()
            .expect("Failed to git init");

        let leaf_dir = root.join("leaf");
        fs::create_dir(&leaf_dir).expect("Failed to create leaf dir");
        fs::write(leaf_dir.join("devenv.nix"), "{ }").expect("Failed to write leaf devenv.nix");

        let mid_dir = root.join("mid");
        fs::create_dir(&mid_dir).expect("Failed to create mid dir");
        fs::write(
            mid_dir.join("devenv.yaml"),
            r#"
imports:
  - ../leaf
"#,
        )
        .expect("Failed to write mid config");

        fs::write(
            root.join("devenv.yaml"),
            r#"
imports:
  - ./leaf
  - ./mid
"#,
        )
        .expect("Failed to write root config");

        let config = Config::load_from(root).expect("Failed to load config");

        let leaf_count = config.imports.iter().filter(|i| *i == "./leaf").count();
        assert_eq!(
            leaf_count, 1,
            "Directory imported both directly and transitively should appear \
             exactly once, got: {:?}",
            config.imports
        );
    }

    #[test]
    fn git_root_absolute_import_without_yaml_is_preserved() {
        // A nested project can import via a git-root-relative absolute path
        // (leading /). Such an import pointing at a directory without its own
        // devenv.yaml must also be preserved and normalized.
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path();

        std::process::Command::new("git")
            .args(["init"])
            .current_dir(root)
            .output()
            .expect("Failed to git init");

        let leaf_dir = root.join("leaf");
        fs::create_dir(&leaf_dir).expect("Failed to create leaf dir");
        fs::write(leaf_dir.join("devenv.nix"), "{ }").expect("Failed to write leaf devenv.nix");

        let mid_dir = root.join("mid");
        fs::create_dir(&mid_dir).expect("Failed to create mid dir");
        fs::write(
            mid_dir.join("devenv.yaml"),
            r#"
imports:
  - /leaf
"#,
        )
        .expect("Failed to write mid config");

        fs::write(
            root.join("devenv.yaml"),
            r#"
imports:
  - ./mid
"#,
        )
        .expect("Failed to write root config");

        let config = Config::load_from(root).expect("Failed to load config");

        assert!(
            config.imports.iter().any(|i| i == "./leaf"),
            "Git-root-relative import of a directory without its own devenv.yaml \
             should be preserved in the resolved imports list, got: {:?}",
            config.imports
        );
    }

    #[cfg(unix)]
    #[test]
    fn input_import_under_symlinked_root_is_not_rejected() {
        // Regression test for input-style imports (e.g. "simple/examples/simple")
        // when the project root is reached through a symlink. On macOS the system
        // temp dir lives under the /var -> /private/var symlink: git reports the
        // physical root while the base path stays logical. The import path does
        // not exist on disk, so validation fell back to lexical normalization of
        // the logical path and wrongly rejected the import as escaping the repo.
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let real_root = temp_dir.path().join("real");
        fs::create_dir(&real_root).expect("Failed to create real root");
        let linked_root = temp_dir.path().join("link");
        std::os::unix::fs::symlink(&real_root, &linked_root).expect("Failed to create symlink");

        std::process::Command::new("git")
            .args(["init"])
            .current_dir(&real_root)
            .output()
            .expect("Failed to git init");

        fs::write(
            real_root.join("devenv.yaml"),
            r#"
inputs:
  simple:
    url: github:cachix/devenv
    flake: false
imports:
  - simple/examples/simple
"#,
        )
        .expect("Failed to write config");

        let config = Config::load_from(&linked_root)
            .expect("Input-style import should not be rejected under a symlinked root");
        assert!(
            config.imports.iter().any(|i| i == "simple/examples/simple"),
            "Input import should be preserved, got: {:?}",
            config.imports
        );
    }

    #[test]
    fn input_import_colliding_with_regular_file_is_not_rejected() {
        // Regression test for an input-style import (e.g. "foo/bar" for input
        // `foo`) when a regular file named `foo` exists in the project root.
        // Canonicalizing the import then fails with NotADirectory rather than
        // NotFound, which must be treated as a missing path, not a hard error.
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().join("project");
        fs::create_dir(&root).expect("Failed to create project dir");

        std::process::Command::new("git")
            .args(["init"])
            .current_dir(&root)
            .output()
            .expect("Failed to git init");

        fs::write(root.join("foo"), "").expect("Failed to create conflicting file");

        fs::write(
            root.join("devenv.yaml"),
            r#"
inputs:
  foo:
    url: github:cachix/devenv
    flake: false
imports:
  - foo/bar
"#,
        )
        .expect("Failed to write config");

        let config = Config::load_from(&root)
            .expect("Input-style import colliding with a regular file should not be rejected");
        assert!(
            config.imports.iter().any(|i| i == "foo/bar"),
            "Input import should be preserved, got: {:?}",
            config.imports
        );
    }

    #[cfg(unix)]
    #[test]
    fn nonexistent_import_escaping_via_symlink_and_dotdot_is_rejected() {
        // `..` must be resolved against the real filesystem, not lexically:
        // with `link -> <outside>`, the import `./link/../missing` resolves to
        // a sibling of the symlink *target* (outside the repo), while lexical
        // normalization would collapse it to `<repo>/missing` (inside).
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let outside = temp_dir.path().join("outside");
        fs::create_dir(&outside).expect("Failed to create outside dir");
        let repo = temp_dir.path().join("repo");
        fs::create_dir(&repo).expect("Failed to create repo dir");
        std::os::unix::fs::symlink(&outside, repo.join("link")).expect("Failed to create symlink");

        let status = std::process::Command::new("git")
            .args(["init"])
            .current_dir(&repo)
            .status()
            .expect("Failed to run git init");
        assert!(status.success(), "git init failed");

        fs::write(
            repo.join("devenv.yaml"),
            r#"
imports:
  - ./link/../missing
"#,
        )
        .expect("Failed to write config");

        let err = Config::load_from(&repo)
            .expect_err("Import escaping the repo through a symlink should be rejected");
        assert!(
            err.to_string().contains("resolves outside"),
            "Expected path traversal error, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn soft_canonicalize_resolves_broken_symlink_target_before_dotdot() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let repo = temp_dir.path().join("repo");
        let outside = temp_dir.path().join("outside");
        fs::create_dir(&repo).expect("Failed to create repo dir");
        fs::create_dir(&outside).expect("Failed to create outside dir");
        std::os::unix::fs::symlink(outside.join("missing-target"), repo.join("link"))
            .expect("Failed to create broken symlink");

        let resolved = Config::soft_canonicalize(&repo.join("link/../missing"))
            .expect("Broken symlink target should be soft-canonicalized");
        assert_eq!(
            resolved,
            outside
                .canonicalize()
                .expect("Failed to canonicalize outside dir")
                .join("missing")
        );
    }

    #[cfg(unix)]
    #[test]
    fn soft_canonicalize_rejects_symlink_loops() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let first = temp_dir.path().join("first");
        let second = temp_dir.path().join("second");
        std::os::unix::fs::symlink(&second, &first).expect("Failed to create first symlink");
        std::os::unix::fs::symlink(&first, &second).expect("Failed to create second symlink");

        let err = Config::soft_canonicalize(&first)
            .expect_err("A symbolic link loop should not be resolved");
        assert!(
            err.to_string()
                .contains("Too many levels of symbolic links"),
            "Expected a symbolic link depth error, got: {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn soft_canonicalize_tolerates_missing_and_non_directory_components() {
        // NotFound and NotADirectory both mean "the path doesn't exist as a
        // directory tree" and start the lexical suffix; other errors (loops,
        // permissions) still fail because containment can't be established.
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir
            .path()
            .canonicalize()
            .expect("Failed to canonicalize temp dir");

        assert_eq!(
            Config::soft_canonicalize(&root.join("missing/deeper"))
                .expect("A missing suffix should be accepted"),
            root.join("missing/deeper")
        );

        let file = root.join("file");
        fs::write(&file, "").expect("Failed to create file");
        assert_eq!(
            Config::soft_canonicalize(&file.join("child"))
                .expect("A non-directory component should be treated as missing"),
            file.join("child")
        );
    }

    #[test]
    fn nonexistent_import_escaping_root_is_rejected() {
        // A non-existent import that lexically escapes the git root must still
        // be rejected by the fallback validation path.
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().join("project");
        fs::create_dir(&root).expect("Failed to create project dir");

        std::process::Command::new("git")
            .args(["init"])
            .current_dir(&root)
            .output()
            .expect("Failed to git init");

        fs::write(
            root.join("devenv.yaml"),
            r#"
imports:
  - ../outside/nonexistent
"#,
        )
        .expect("Failed to write config");

        let err = Config::load_from(&root).expect_err("Escaping import should be rejected");
        assert!(
            err.to_string().contains("resolves outside"),
            "Expected path traversal error, got: {err}"
        );
    }

    #[test]
    fn check_version_none_always_passes() {
        let config = Config::default();
        assert!(config.check_version("2.0.7").is_ok());
    }

    #[test]
    fn check_version_false_always_passes() {
        let config = Config {
            require_version: Some(RequireVersion::Match(false)),
            ..Default::default()
        };
        assert!(config.check_version("2.0.7").is_ok());
    }

    #[test]
    fn check_version_true_deferred_to_nix() {
        let config = Config {
            require_version: Some(RequireVersion::Match(true)),
            ..Default::default()
        };
        // `true` is checked during Nix evaluation, so Rust check always passes
        assert!(config.check_version("2.0.7").is_ok());
        assert!(config.requires_version_match());
    }

    #[test]
    fn check_version_exact_match() {
        let config = Config {
            require_version: Some(RequireVersion::Constraint("2.0.7".to_string())),
            ..Default::default()
        };
        assert!(config.check_version("2.0.7").is_ok());
        assert!(config.check_version("2.0.8").is_err());
    }

    #[test]
    fn check_version_gte() {
        let config = Config {
            require_version: Some(RequireVersion::Constraint(">=2.0.0".to_string())),
            ..Default::default()
        };
        assert!(config.check_version("2.0.0").is_ok());
        assert!(config.check_version("2.0.7").is_ok());
        assert!(config.check_version("3.0.0").is_ok());
        assert!(config.check_version("1.9.9").is_err());
    }

    #[test]
    fn check_version_lt() {
        let config = Config {
            require_version: Some(RequireVersion::Constraint("<3.0.0".to_string())),
            ..Default::default()
        };
        assert!(config.check_version("2.0.7").is_ok());
        assert!(config.check_version("3.0.0").is_err());
    }

    #[test]
    fn check_version_two_component() {
        let config = Config {
            require_version: Some(RequireVersion::Constraint(">=2.1".to_string())),
            ..Default::default()
        };
        assert!(config.check_version("2.1.0").is_ok());
        assert!(config.check_version("2.1.5").is_ok());
        assert!(config.check_version("2.0.9").is_err());
    }

    #[test]
    fn check_version_invalid_constraint() {
        let config = Config {
            require_version: Some(RequireVersion::Constraint(">=abc".to_string())),
            ..Default::default()
        };
        assert!(config.check_version("2.0.7").is_err());
    }

    #[test]
    fn check_version_invalid_current() {
        let config = Config {
            require_version: Some(RequireVersion::Constraint(">=2.0.0".to_string())),
            ..Default::default()
        };
        assert!(config.check_version("not-a-version").is_err());
    }

    #[test]
    fn require_version_yaml_bool() {
        let yaml = "require_version: true\n";
        let parsed: serde_norway::Value = serde_norway::from_str(yaml).unwrap();
        let rv: RequireVersion =
            serde_norway::from_value(parsed["require_version"].clone()).unwrap();
        assert_eq!(rv, RequireVersion::Match(true));
    }

    #[test]
    fn require_version_yaml_string() {
        let yaml = "require_version: \">=2.0.0\"\n";
        let parsed: serde_norway::Value = serde_norway::from_str(yaml).unwrap();
        let rv: RequireVersion =
            serde_norway::from_value(parsed["require_version"].clone()).unwrap();
        assert_eq!(rv, RequireVersion::Constraint(">=2.0.0".to_string()));
    }

    #[test]
    fn cachix_auth_token_yaml_bool() {
        let enabled: CachixAuthToken = serde_norway::from_str("true").unwrap();
        assert_eq!(enabled, CachixAuthToken::Enabled(true));
        assert_eq!(enabled.secret_name(), Some("CACHIX_AUTH_TOKEN"));
        assert!(enabled.is_required());

        let disabled: CachixAuthToken = serde_norway::from_str("false").unwrap();
        assert_eq!(disabled, CachixAuthToken::Enabled(false));
        assert_eq!(disabled.secret_name(), None);
        assert!(!disabled.is_required());
    }

    #[test]
    fn cachix_auth_token_yaml_string() {
        let setting: CachixAuthToken = serde_norway::from_str("MY_TEAM_CACHIX_TOKEN").unwrap();
        assert_eq!(
            setting,
            CachixAuthToken::Name("MY_TEAM_CACHIX_TOKEN".to_string())
        );
        assert_eq!(setting.secret_name(), Some("MY_TEAM_CACHIX_TOKEN"));
        assert!(setting.is_required());
    }

    #[test]
    fn cachix_auth_token_loads_through_devenv_config() {
        let enabled = load_yaml("secretspec:\n  enable: true\n  cachix_auth_token: true\n");
        assert_eq!(
            enabled.secretspec.unwrap().cachix_auth_token,
            Some(CachixAuthToken::Enabled(true))
        );

        let named =
            load_yaml("secretspec:\n  enable: true\n  cachix_auth_token: MY_TEAM_CACHIX_TOKEN\n");
        assert_eq!(
            named.secretspec.unwrap().cachix_auth_token,
            Some(CachixAuthToken::Name("MY_TEAM_CACHIX_TOKEN".to_string()))
        );
    }

    fn load_yaml(yaml: &str) -> Config {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        fs::write(temp_dir.path().join("devenv.yaml"), yaml).expect("Failed to write devenv.yaml");
        Config::load_from(temp_dir.path()).expect("Failed to load config")
    }

    const SNAKE_CASE_INPUT: &str = r#"
allow_unfree: true
allow_broken: true
allow_unsupported_system: true
permitted_insecure_packages: ["pkg1"]
strict_ports: true
nixpkgs:
  cuda_support: true
  cuda_capabilities: ["8.0"]
  rocm_support: true
  allow_non_source: true
  permitted_unfree_packages: ["terraform"]
  allowlisted_licenses: ["mit"]
  blocklisted_licenses: ["unfree"]
  android_sdk:
    accept_license: true
  per_platform:
    x86_64-linux:
      allow_broken: true
"#;

    const CAMELCASE_INPUT: &str = r#"
allowUnfree: true
allowBroken: true
allowUnsupportedSystem: true
permittedInsecurePackages: ["pkg1"]
strictPorts: true
nixpkgs:
  cudaSupport: true
  cudaCapabilities: ["8.0"]
  rocmSupport: true
  allowNonSource: true
  permittedUnfreePackages: ["terraform"]
  allowlistedLicenses: ["mit"]
  blocklistedLicenses: ["unfree"]
  android_sdk:
    acceptLicense: true
  per-platform:
    x86_64-linux:
      allowBroken: true
"#;

    // devenv.yaml input contract: snake_case parses, serializes pure snake_case.
    #[test]
    fn devenv_yaml_snake_case_parses() {
        let cfg = load_yaml(SNAKE_CASE_INPUT);
        let expected: serde_norway::Value = serde_norway::from_str(
            r#"
allow_unfree: true
allow_unsupported_system: true
allow_broken: true
nixpkgs:
  allow_non_source: true
  cuda_support: true
  cuda_capabilities: ["8.0"]
  rocm_support: true
  permitted_unfree_packages: ["terraform"]
  android_sdk:
    accept_license: true
  per_platform:
    x86_64-linux:
      allow_broken: true
permitted_insecure_packages: ["pkg1"]
strict_ports: true
"#,
        )
        .unwrap();
        assert_eq!(serde_norway::to_value(&cfg).unwrap(), expected);

        // skip_serializing fields don't appear in Value; check directly.
        let nixpkgs = cfg.nixpkgs.unwrap();
        assert_eq!(nixpkgs.config_.allowlisted_licenses, vec!["mit"]);
        assert_eq!(nixpkgs.config_.blocklisted_licenses, vec!["unfree"]);
    }

    // devenv.yaml input contract: camelCase aliases load equivalently to snake_case.
    // TODO(v3.0): remove together with the camelCase aliases.
    #[test]
    fn devenv_yaml_camelcase_aliases_back_compat() {
        let snake = load_yaml(SNAKE_CASE_INPUT);
        let camel = load_yaml(CAMELCASE_INPUT);
        assert_eq!(
            serde_norway::to_value(&camel).unwrap(),
            serde_norway::to_value(&snake).unwrap()
        );
        // skip_serializing fields don't appear in Value; check directly.
        let snake_nixpkgs = snake.nixpkgs.unwrap();
        let camel_nixpkgs = camel.nixpkgs.unwrap();
        assert_eq!(
            camel_nixpkgs.config_.allowlisted_licenses,
            snake_nixpkgs.config_.allowlisted_licenses
        );
        assert_eq!(
            camel_nixpkgs.config_.blocklisted_licenses,
            snake_nixpkgs.config_.blocklisted_licenses
        );
    }

    // Platform merge: Vec fields accumulate across layers (deprecated top-level
    // → nixpkgs base → per_platform.<system>). Same semantics as imports merge.
    #[test]
    fn nixpkgs_config_platform_merge_appends_vecs() {
        let yaml = r#"
permitted_insecure_packages: ["from-top"]
nixpkgs:
  cuda_capabilities: ["7.5"]
  permitted_insecure_packages: ["from-base"]
  per_platform:
    x86_64-linux:
      cuda_capabilities: ["8.0"]
      permitted_insecure_packages: ["from-platform"]
"#;
        let cfg = load_yaml(yaml).nixpkgs_config("x86_64-linux");
        assert_eq!(cfg.cuda_capabilities, vec!["7.5", "8.0"]);
        assert_eq!(
            cfg.permitted_insecure_packages,
            vec!["from-top", "from-base", "from-platform"]
        );
    }

    // Platform merge: bool fields OR across layers (any true wins).
    #[test]
    fn nixpkgs_config_platform_merge_ors_bools() {
        let yaml = r#"
nixpkgs:
  allow_unfree: false
  per_platform:
    x86_64-linux:
      allow_unfree: true
"#;
        assert!(load_yaml(yaml).nixpkgs_config("x86_64-linux").allow_unfree);
    }

    // Deprecated top-level fields still feed the platform merge (lowest layer).
    #[test]
    fn nixpkgs_config_reads_deprecated_top_level_fields() {
        let yaml = r#"
allow_unfree: true
permitted_insecure_packages: ["from-top"]
"#;
        let cfg = load_yaml(yaml).nixpkgs_config("x86_64-linux");
        assert!(cfg.allow_unfree);
        assert_eq!(cfg.permitted_insecure_packages, vec!["from-top"]);
    }

    #[test]
    fn config_write_includes_schema_comment() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().expect("Failed to create temp directory");
        let base_path = temp_dir.path();

        let mut config = Config::default();
        config
            .add_input("nixpkgs-python", "github:cachix/nixpkgs-python", &[])
            .expect("Failed to add an input to config");
        config
            .write_to(base_path)
            .expect("Failed to write config file");

        let yaml_path = base_path.join(YAML_CONFIG);
        let read_content = fs::read_to_string(&yaml_path).expect("Failed to read devenv.yaml");
        assert!(
            read_content.starts_with(
                "# yaml-language-server: $schema=https://devenv.sh/devenv.schema.json\n"
            ),
            "Config file should start with schema comment, but got: {}",
            read_content
        );
    }
}
