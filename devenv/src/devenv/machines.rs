use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::cli::{DiskoMode, InstallPhase};

use cli_table::{Table, WithTitle};
use devenv_activity::{ActivityInstrument, activity};
use devenv_core::{cachix::CACHIX_AUTH_TOKEN_ENV, settings::SecretSettings};
use futures::stream::StreamExt;
use miette::{IntoDiagnostic, Result, WrapErr, bail, miette};
use secrecy::{ExposeSecret, SecretSlice};
use serde::{Deserialize, Serialize};
use tokio::process;

use super::Devenv;
mod impact;
use impact::{Facts, Finding};

const MACHINE_FACTS_PATH: &str = "etc/devenv/machine-facts.json";
// Bind facts to a fixed generation. A missing file on an older system is
// represented by null; unreadable files and transport failures remain errors.
const MACHINE_FACTS_OBSERVATION: &str = r#"set -eu
# devenv-machine-facts-v1
running=$(readlink -e /run/current-system)
printf '%s\n' "$running"
if test -e "$running/etc/devenv/machine-facts.json"; then
  cat "$running/etc/devenv/machine-facts.json"
else
  printf 'null\n'
fi
test "$(readlink -e /run/current-system)" = "$running"
"#;

/// Default SSH options applied to every connection opened by `devenv
/// machines`. OpenSSH keeps the first value it obtains for most options, so
/// configured `target.sshOpts` must be placed before these defaults.
const DEFAULT_SSH_OPTS: &[&str] = &[
    "-o",
    "StrictHostKeyChecking=accept-new",
    "-o",
    "ConnectTimeout=10",
];

/// Non-overridable SSH policy for an install that will transmit local file
/// payloads. It is prepended even before configured options because OpenSSH's
/// first-value-wins semantics make these settings authoritative.
const SENSITIVE_INSTALL_SSH_OPTS: &[&str] = &[
    "-o",
    "StrictHostKeyChecking=yes",
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "ForwardAgent=no",
    "-o",
    "ForwardX11=no",
    "-o",
    "PermitLocalCommand=no",
    "-o",
    "RequestTTY=no",
    "-o",
    // SendEnv is additive across command-line and ssh_config sources. A
    // negative wildcard removes every inherited name, including ambient
    // provider credentials that an AcceptEnv-enabled server would receive.
    "SendEnv=-*",
];

/// Unique launcher installed in the NixOS system path for target-side
/// resolution. It execs devenv's bundled SecretSpec by exact store path,
/// avoiding collisions with other packages that provide `bin/secretspec`.
const TARGET_SECRETSPEC_LAUNCHER: &str = "devenv-machines-secretspec";
const NIXOS_FACTER_COMMAND: &str = "nixos-facter";
const MACHINE_EXECUTOR: &str =
    "/nix/var/nix/gcroots/devenv-machines/executor/bin/devenv-machine-deploy";

/// Overall bound on watching one target-side transaction.
const TRANSACTION_OBSERVATION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(900);
/// How often the controller re-reads the target's view of the transaction.
const TRANSACTION_OBSERVATION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// Bound on one captured request to a machine over SSH.
const MACHINE_SSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// How long the controller keeps watching this transaction without a positive
/// answer about its own ID. The executor answers `unknown` while it cannot see
/// the activation unit (start, switch, health check, reboot), and a status
/// round trip can fail while the target is busy; both are gaps in observation,
/// not decisions. The window leaves room for several full SSH attempts; past
/// it the controller stops guessing.
const TRANSACTION_OBSERVATION_GAP: std::time::Duration = std::time::Duration::from_secs(90);

/// What one validated status document says about the transaction.
///
/// Only terminal outcomes are decisions about the deployment. `unknown` means
/// the target answered for this transaction but could not report its progress.
#[derive(Debug, PartialEq)]
enum TransactionDecision {
    Succeeded,
    RolledBack(String),
    RollbackFailed(String),
    Failed(String),
    AwaitingConfirmation,
    Pending,
    Unknown(Option<String>),
}

impl TransactionDecision {
    /// Interpret a status document. The version and the ID bind the answer to
    /// this transaction, so a malformed, unsupported, or foreign response must
    /// fail closed instead of being read as progress.
    fn from_status(status: &serde_json::Value, id: &str, name: &str) -> Result<Self> {
        if status["version"].as_u64() != Some(1) {
            bail!(
                "Unsupported executor status version on {name}; inspect the target before retrying"
            );
        }
        if status["id"].as_str() != Some(id) {
            bail!(
                "Target reports a different transaction; inspect `devenv machines status {name}`"
            );
        }
        Ok(match status["outcome"].as_str() {
            Some("succeeded") => Self::Succeeded,
            Some("rolled-back") => Self::RolledBack(
                status["error"]
                    .as_str()
                    .unwrap_or("deployment was not confirmed")
                    .to_string(),
            ),
            Some("rollback-failed") => Self::RollbackFailed(
                status["rollbackError"]
                    .as_str()
                    .unwrap_or("previous system could not be restored")
                    .to_string(),
            ),
            Some("failed") => Self::Failed(
                status["error"]
                    .as_str()
                    .unwrap_or("activation failed")
                    .to_string(),
            ),
            Some("pending") if status["phase"].as_str() == Some("awaiting-confirmation") => {
                Self::AwaitingConfirmation
            }
            Some("pending") => Self::Pending,
            Some("unknown") => {
                Self::Unknown(status["observationError"].as_str().map(str::to_string))
            }
            _ => bail!(
                "Transaction {id} has an unknown outcome; inspect `devenv machines status {name}`"
            ),
        })
    }
}

/// The result of one read-only look at a target-side transaction.
enum TransactionObservation {
    /// The target answered for this transaction.
    Decision(TransactionDecision),
    /// The status round trip failed; nothing is known about progress.
    Unreachable(String),
}

/// The time left to observe a transaction, never negative.
///
/// Observation ends at the earlier of the overall deadline and the tolerated
/// gap since the last positive observation. Nothing is issued, acted on, or
/// slept past that point, so both bounds share this one calculation.
fn transaction_observation_window(
    last_positive: tokio::time::Instant,
    deadline: tokio::time::Instant,
) -> std::time::Duration {
    (last_positive + TRANSACTION_OBSERVATION_GAP)
        .min(deadline)
        .saturating_duration_since(tokio::time::Instant::now())
}

/// Why watching this transaction must stop, if it must.
///
/// Called before a status round trip is issued and again before its answer is
/// acted on: an answer that arrives after the window closed is not progress,
/// and must not confirm or succeed a deployment. When both cutoffs have
/// passed, the closed overall deadline is reported ahead of a lost gap.
fn transaction_observation_expired(
    id: &str,
    name: &str,
    deadline: tokio::time::Instant,
    last_positive: tokio::time::Instant,
    gap_reason: &str,
) -> Option<miette::Report> {
    if !transaction_observation_window(last_positive, deadline).is_zero() {
        return None;
    }
    if tokio::time::Instant::now() >= deadline {
        return Some(miette!(
            "Timed out observing transaction {id}; it may still be running. Inspect `devenv machines status {name}`"
        ));
    }
    Some(miette!(
        "Lost observation of transaction {id} on {name} for {}s: {gap_reason}. Activation runs on the target; reconnect with `devenv machines status {name}`.",
        TRANSACTION_OBSERVATION_GAP.as_secs()
    ))
}

/// Whether a confirm reply proves this transaction succeeded.
///
/// The executor persists the terminal state before it answers.
fn transaction_confirmation(status: &serde_json::Value, id: &str) -> bool {
    status["version"].as_u64() == Some(1)
        && status["id"].as_str() == Some(id)
        && status["phase"].as_str() == Some("succeeded")
}

// Observe a fixed running generation, and reject an observable concurrent
// profile/switch change. No helper installation or target mutation is needed.
const MACHINE_PLAN_OBSERVATION: &str = r#"set -eu
running=$(readlink -e /run/current-system)
profile=$(readlink -e /nix/var/nix/profiles/system)
printf 'devenv-machine-plan-v1\n%s\n%s\n' "$running" "$profile"
nix-store --query --requisites "$running"
test "$(readlink -e /run/current-system)" = "$running"
test "$(readlink -e /nix/var/nix/profiles/system)" = "$profile"
"#;

fn validate_plan_store_path(path: &str) -> Result<()> {
    let valid = path
        .strip_prefix("/nix/store/")
        .and_then(|p| p.split_once('-'))
        .is_some_and(|(hash, name)| {
            hash.len() == 32
                && hash
                    .bytes()
                    .all(|c| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&c))
                && !name.is_empty()
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c))
        });
    if !valid {
        bail!("Invalid store path in deployment preview: {path:?}");
    }
    Ok(())
}

fn parse_plan_observation(output: &str) -> Result<(String, String, BTreeSet<String>)> {
    let mut lines = output.lines();
    if lines.next() != Some("devenv-machine-plan-v1") {
        bail!("Invalid target response for deployment preview");
    }
    let running = lines
        .next()
        .ok_or_else(|| miette!("Missing running system in deployment preview"))?;
    let profile = lines
        .next()
        .ok_or_else(|| miette!("Missing system profile in deployment preview"))?;
    validate_plan_store_path(running)?;
    validate_plan_store_path(profile)?;
    let mut closure = BTreeSet::new();
    for path in lines {
        validate_plan_store_path(path)?;
        closure.insert(path.to_owned());
    }
    if !closure.contains(running) {
        bail!("Target closure is missing its running system; deployment preview is incomplete");
    }
    Ok((running.to_owned(), profile.to_owned(), closure))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MachinePlan {
    version: u64,
    scope: String,
    machines: BTreeMap<String, MachinePlanEntry>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MachinePlanEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    target: Option<String>,
    ssh_opts: Vec<String>,
    system: String,
    nixos: Option<NixosPlan>,
    nix_darwin: Option<String>,
    home_manager: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NixosPlan {
    current_system: String,
    current_profile: String,
    requested_system: String,
    executor: String,
    system_changed: bool,
    profile_changed: bool,
    added_store_paths: Vec<String>,
    removed_store_paths: Vec<String>,
    current_facts: Option<Facts>,
    requested_facts: Facts,
    findings: Vec<Finding>,
}

impl MachinePlanEntry {
    /// Every pinned output, its GC root label, and required entry point.
    fn outputs(&self) -> Vec<(&str, &str, &str)> {
        let mut outputs = Vec::new();
        if let Some(nixos) = &self.nixos {
            outputs.push((
                "system",
                nixos.requested_system.as_str(),
                "bin/switch-to-configuration",
            ));
            outputs.push((
                "executor",
                nixos.executor.as_str(),
                "bin/devenv-machine-deploy",
            ));
        }
        if let Some(path) = &self.nix_darwin {
            outputs.push(("nix-darwin", path.as_str(), "activate"));
        }
        if let Some(path) = &self.home_manager {
            outputs.push(("home-manager", path.as_str(), "activate"));
        }
        outputs
    }
}

impl MachinePlan {
    fn summary(&self) -> String {
        let mut output = String::from("Fleet deployment plan:\n");
        for (name, entry) in &self.machines {
            output.push_str(&format!(
                "\n{name} ({})\n",
                entry.target.as_deref().unwrap_or("local")
            ));
            if let Some(image) = &entry.image {
                output.push_str(&format!("  Image: {image} ({})\n", entry.system));
            }
            if let Some(nixos) = &entry.nixos {
                output.push_str(&format!("  NixOS: transactional rollback\n  Running:   {}\n  Profile:   {}\n  Requested: {}\n  Executor:  {}\n  Closure: +{} / -{} store paths\n",
                    nixos.current_system, nixos.current_profile, nixos.requested_system,
                    nixos.executor, nixos.added_store_paths.len(), nixos.removed_store_paths.len()));
                output.push_str(&impact::summary(&nixos.findings));
            }
            if let Some(path) = &entry.nix_darwin {
                output.push_str(&format!(
                    "  nix-darwin: {path} (direct activation, no automatic rollback)\n"
                ));
            }
            if let Some(path) = &entry.home_manager {
                output.push_str(&format!(
                    "  home-manager: {path} (direct activation, no automatic rollback)\n"
                ));
            }
        }
        output
    }

    fn parse(input: &str) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_str(input)
            .into_diagnostic()
            .wrap_err("Invalid deployment plan")?;
        if !matches!(value["version"].as_u64(), Some(4 | 5)) {
            bail!("Apply requires a version 4 or 5 fleet deployment plan; regenerate older plans");
        }
        if value["version"].as_u64() == Some(4)
            && value["machines"]
                .as_object()
                .is_some_and(|machines| machines.values().any(|entry| !entry["image"].is_null()))
        {
            bail!("Image deployment identities require a version 5 plan");
        }
        let plan: Self = serde_json::from_value(value)
            .into_diagnostic()
            .wrap_err("Invalid deployment plan")?;
        if plan.scope != "fleet" || plan.machines.is_empty() {
            bail!("Apply requires a nonempty fleet deployment plan");
        }
        for (name, entry) in &plan.machines {
            validate_machine_name(name)?;
            if let Some(image) = &entry.image
                && (!matches!(image.as_str(), "amazon" | "google-compute") || entry.nixos.is_none())
            {
                bail!("Invalid image deployment identity for {name}");
            }
            if let Some(target) = &entry.target {
                SshTarget::parse(target)?;
            }
            if (entry.nixos.is_some() && entry.nix_darwin.is_some())
                || ((entry.nixos.is_some() || entry.nix_darwin.is_some()) && entry.target.is_none())
                || entry.outputs().is_empty()
            {
                bail!("Invalid deployment roles or target for {name}");
            }
            for (_, path, _) in entry.outputs() {
                validate_plan_store_path(path)?;
            }
            if let Some(nixos) = &entry.nixos {
                nixos.requested_facts.validate()?;
                if let Some(facts) = &nixos.current_facts {
                    facts.validate()?;
                }
                if nixos.findings
                    != impact::analyze(nixos.current_facts.as_ref(), &nixos.requested_facts)
                {
                    bail!("Inconsistent access findings for {name}; create a new plan");
                }
                for path in [&nixos.current_system, &nixos.current_profile]
                    .into_iter()
                    .chain(&nixos.added_store_paths)
                    .chain(&nixos.removed_store_paths)
                {
                    validate_plan_store_path(path)?;
                }
                if nixos.system_changed != (nixos.current_system != nixos.requested_system)
                    || nixos.profile_changed != (nixos.current_profile != nixos.requested_system)
                {
                    bail!("Inconsistent deployment plan for {name}");
                }
            }
        }
        Ok(plan)
    }
}

/// Workstation-side SecretSpec selectors that must not leak into target
/// resolution through an OpenSSH `SendEnv` rule. Removing them from the local
/// ssh process leaves target-native environment and global configuration intact.
const TARGET_SECRETSPEC_LOCAL_ENV: &[&str] = &[
    "SECRETSPEC_FILE",
    "SECRETSPEC_PROFILE",
    "SECRETSPEC_PROVIDER",
    "SECRETSPEC_REASON",
    "SECRETSPEC_SCOPE",
];

type BootstrapValues = HashMap<String, SecretSlice<u8>>;
type TargetBootstrapManifests = HashMap<String, SecretSlice<u8>>;
type InstallFileValues = HashMap<String, SecretSlice<u8>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RebootSshOutcome {
    Accepted,
    VerifyTransition,
    Rejected,
}

fn classify_reboot_ssh_status(status: &std::process::ExitStatus) -> RebootSshOutcome {
    if status.success() {
        RebootSshOutcome::Accepted
    } else if status.code() == Some(255) {
        RebootSshOutcome::VerifyTransition
    } else {
        RebootSshOutcome::Rejected
    }
}

fn boot_change_observed(
    previous_boot_id: &str,
    observed_boot_id: Option<&str>,
    accept_unreachable: bool,
) -> bool {
    match observed_boot_id {
        Some(boot_id) => boot_id != previous_boot_id,
        None => accept_unreachable,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum SecretspecExecution {
    #[default]
    Local,
    Target,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct MachineSecretspec {
    #[serde(default)]
    execution: SecretspecExecution,
    provider: Option<String>,
    profile: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct MachineMeta {
    system: Option<String>,
    #[serde(default)]
    systems: Vec<String>,
    #[serde(rename = "imageFormats", default)]
    image_formats: Vec<String>,
    target: MachineTarget,
    #[serde(rename = "hasNixos")]
    has_nixos: bool,
    #[serde(rename = "hasNixDarwin")]
    has_nix_darwin: bool,
    #[serde(rename = "hasHomeManager")]
    has_home_manager: bool,
    #[serde(rename = "kexecImage")]
    kexec_image: Option<String>,
    #[serde(rename = "kexecPostSshPort")]
    kexec_post_ssh_port: Option<u16>,
    #[serde(rename = "copyHostKeys")]
    copy_host_keys: bool,
    #[serde(default)]
    secretspec: MachineSecretspec,
    #[serde(rename = "secrets", default)]
    bootstrap_secrets: Vec<BootstrapSecret>,
    #[serde(rename = "extraFiles", default)]
    extra_files: BTreeMap<String, ExtraFile>,
    #[serde(rename = "encryptionKeys", default)]
    encryption_keys: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ExtraFile {
    source: String,
    owner: String,
    mode: String,
}

#[derive(Debug, Clone, Deserialize)]
struct BootstrapSecret {
    target: String,
    secret: String,
    owner: String,
    mode: String,
}

struct TargetBootstrapInstall<'a> {
    secrets: &'a [BootstrapSecret],
    settings: &'a MachineSecretspec,
    toplevel: &'a Path,
    manifest: &'a SecretSlice<u8>,
}

/// Sanity check surfaced from the machine's evaluated NixOS config. Loaded
/// lazily per machine at install time through the same `_nixosEval` thunk that
/// produces the toplevel.
#[derive(Debug, Clone, Deserialize)]
struct MachineInstallCheck {
    #[serde(rename = "hasRootAuth")]
    has_root_auth: bool,
    #[serde(rename = "hasDisko")]
    has_disko: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct MachineTarget {
    #[serde(default)]
    system: Option<String>,
    #[serde(default)]
    image: Option<String>,
    host: Option<String>,
    #[serde(rename = "sshOpts")]
    ssh_opts: Vec<String>,
}

impl MachineMeta {
    fn deployment_system(&self, name: &str) -> Result<&str> {
        if self.image_formats.is_empty() {
            return self
                .system
                .as_deref()
                .ok_or_else(|| miette!("machines.{name} is missing its system"));
        }
        let system = self.target.system.as_deref().or_else(|| {
            (self.systems.len() == 1).then(|| self.systems[0].as_str())
        }).ok_or_else(|| miette!("machines.{name}.target.system is required when multiple image systems are configured"))?;
        if !self.systems.iter().any(|candidate| candidate == system) {
            bail!("machines.{name}.target.system must select a configured image system");
        }
        Ok(system)
    }

    fn deployment_image(&self, name: &str) -> Result<Option<String>> {
        if self.image_formats.is_empty() {
            return Ok(None);
        }
        self.deployment_system(name)?;
        let image = self.target.image.as_deref().or_else(|| {
            (self.image_formats.len() == 1).then(|| self.image_formats[0].as_str())
        }).ok_or_else(|| miette!("machines.{name}.target.image is required when multiple image formats are configured"))?;
        if !self
            .image_formats
            .iter()
            .any(|candidate| candidate == image)
        {
            bail!("machines.{name}.target.image must select a configured image format");
        }
        Ok(Some(image.to_owned()))
    }
}

// Metadata only: selecting an image must not force a NixOS evaluation or build.
fn select_machine_images(
    meta: &BTreeMap<String, MachineMeta>,
    name: Option<&str>,
    system: Option<&str>,
    image: Option<&str>,
) -> Result<Vec<(String, String, String)>> {
    let name = match name {
        Some(name) => name,
        None => {
            let name = meta
                .keys()
                .next()
                .ok_or_else(|| miette!("No machines configured in devenv.nix"))?;
            if meta.len() > 1 {
                bail!(
                    "Multiple machines configured. Specify the machine name last. Available machines include {}",
                    meta.keys().cloned().collect::<Vec<_>>().join(", ")
                );
            }
            name
        }
    };
    validate_machine_name(name)?;
    let machine = meta
        .get(name)
        .ok_or_else(|| miette!("Unknown machine: {name}"))?;
    if machine.image_formats.is_empty() {
        bail!("machines.{name} has no images configured");
    }
    if let Some(system) = system
        && !machine.systems.iter().any(|candidate| candidate == system)
    {
        bail!("Unknown image system {system:?} for machines.{name}");
    }
    if let Some(image) = image
        && !machine
            .image_formats
            .iter()
            .any(|candidate| candidate == image)
    {
        bail!("Unknown image format {image:?} for machines.{name}");
    }
    let mut selected = Vec::new();
    for target_system in &machine.systems {
        for format in &machine.image_formats {
            if system.is_none_or(|system| system == target_system)
                && image.is_none_or(|image| image == format)
            {
                selected.push((name.to_owned(), target_system.clone(), format.clone()));
            }
        }
    }
    Ok(selected)
}

/// Facts collected from a preflight SSH probe on the install target.
/// Parsed from key=value lines emitted by the probe script. `uid` remains
/// unset for empty or malformed output so install preflight fails closed.
#[derive(Debug, Default)]
struct HostFacts {
    uid: Option<u32>,
    has_tar: bool,
    has_curl: bool,
}

impl HostFacts {
    fn parse(output: &str) -> Self {
        let mut facts = HostFacts::default();
        for line in output.lines() {
            let line = line.trim();
            if let Some(val) = line.strip_prefix("user=") {
                facts.uid = val.parse().ok();
            } else if let Some(val) = line.strip_prefix("has_tar=") {
                facts.has_tar = val == "1";
            } else if let Some(val) = line.strip_prefix("has_curl=") {
                facts.has_curl = val == "1";
            }
        }
        facts
    }
}

/// A parsed SSH destination for a machine's `target.host`.
///
/// Accepts `user@host`, `user@host:port`, `user@[ipv6]`,
/// `user@[ipv6]:port`, and `ssh://user@host:port`.
/// `user` is optional to match SSH's own semantics, but devenv itself never
/// produces a target without a user — doc: "logs in as `root` and does not
/// escalate with sudo".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SshTarget {
    user: Option<String>,
    host: String,
    port: Option<u16>,
}

/// A conservative identity for the physical host behind an SSH target.
///
/// User and port are deliberately excluded: two machine entries that use
/// different SSH accounts or endpoints can still reach the host whose disks
/// an install is replacing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MachineHostIdentity(String);

impl SshTarget {
    pub(crate) fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            bail!("target.host cannot be empty");
        }
        let rest = trimmed.strip_prefix("ssh://").unwrap_or(trimmed);

        let (user, after_user) = match rest.split_once('@') {
            Some((u, r)) => (Some(u.to_string()), r),
            None => (None, rest),
        };

        let (host, port) = if let Some(after_open_bracket) = after_user.strip_prefix('[') {
            let closing_bracket = after_open_bracket.find(']').ok_or_else(|| {
                miette!("target.host '{input}' has an unterminated bracketed host component")
            })?;
            let address = &after_open_bracket[..closing_bracket];
            if address.is_empty() {
                bail!("target.host '{input}' has an empty host component");
            }
            let suffix = &after_open_bracket[closing_bracket + 1..];
            let port = match suffix {
                "" => None,
                _ => Some(parse_ssh_port(
                    input,
                    suffix.strip_prefix(':').ok_or_else(|| {
                        miette!(
                            "target.host '{input}' has invalid content after its bracketed host component"
                        )
                    })?,
                )?),
            };
            (format!("[{address}]"), port)
        } else {
            match after_user.rsplit_once(':') {
                Some((h, p)) => {
                    let port = parse_ssh_port(input, p)?;
                    (h.to_string(), Some(port))
                }
                None => (after_user.to_string(), None),
            }
        };

        if host.is_empty() {
            bail!("target.host '{input}' has an empty host component");
        }

        Ok(SshTarget { user, host, port })
    }

    /// Destination string suitable as the positional argument to `ssh`.
    pub(crate) fn ssh_destination(&self) -> String {
        match &self.user {
            Some(u) => format!("{u}@{}", self.host),
            None => self.host.clone(),
        }
    }

    /// URI suitable as the argument to `nix copy --to`.
    pub(crate) fn nix_copy_uri(&self) -> String {
        let mut uri = String::from("ssh://");
        if let Some(u) = &self.user {
            uri.push_str(u);
            uri.push('@');
        }
        uri.push_str(&self.host);
        if let Some(p) = self.port {
            uri.push(':');
            uri.push_str(&p.to_string());
        }
        uri
    }

    pub(crate) fn port(&self) -> Option<u16> {
        self.port
    }

    fn host_identity(&self) -> MachineHostIdentity {
        let unbracketed = self
            .host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(&self.host);
        let normalized = unbracketed
            .parse::<IpAddr>()
            .map(|address| address.to_string())
            .unwrap_or_else(|_| unbracketed.trim_end_matches('.').to_ascii_lowercase());
        MachineHostIdentity(normalized)
    }
}

fn selected_host_identities(
    meta: &BTreeMap<String, MachineMeta>,
    names: &[String],
) -> Result<HashSet<MachineHostIdentity>> {
    names
        .iter()
        .map(|name| {
            let host = meta[name]
                .target
                .host
                .as_deref()
                .expect("selected install machines have a target.host");
            SshTarget::parse(host)
                .map(|target| target.host_identity())
                .wrap_err_with(|| format!("Invalid machines.{name}.target.host"))
        })
        .collect()
}

/// Build a Nix `builders` config line from the machines metadata. Each
/// machine with `target.host` set and a matching `system` becomes a
/// candidate remote builder. Returns `None` if no builders are available.
///
/// Format: `ssh://user@host system` (one entry per builder), joined by `;`
/// for Nix's `builders` setting.
fn resolve_builders_config(
    meta: &BTreeMap<String, MachineMeta>,
    excluded: &HashSet<MachineHostIdentity>,
) -> Result<Option<String>> {
    let entries: Vec<String> = meta
        .iter()
        .filter(|(_, m)| m.target.host.is_some())
        .map(|(name, m)| -> Result<Option<String>> {
            let host = m
                .target
                .host
                .as_deref()
                .expect("builder candidates have target.host");
            let target = SshTarget::parse(host)
                .wrap_err_with(|| format!("Invalid machines.{name}.target.host"))?;
            if excluded.contains(&target.host_identity()) {
                return Ok(None);
            }
            if !m.target.ssh_opts.is_empty() {
                bail!(
                    "machines.{name}.target.sshOpts cannot be represented in Nix's per-builder configuration. \
                     Move the required SSH settings to an ssh_config Host alias used by target.host, or remove \
                     target.sshOpts before using --use-machines-as-builders."
                );
            }
            Ok(Some(format!(
                "{} {}",
                target.nix_copy_uri(),
                m.deployment_system(name)?
            )))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    if entries.is_empty() {
        Ok(None)
    } else {
        Ok(Some(entries.join(" ; ")))
    }
}

fn configure_remote_builders(
    devenv: &Devenv,
    meta: &BTreeMap<String, MachineMeta>,
    excluded: &HashSet<MachineHostIdentity>,
) -> Result<()> {
    let Some(builders) = resolve_builders_config(meta, excluded)? else {
        return Ok(());
    };
    if devenv.cnix().is_none() {
        bail!("--use-machines-as-builders currently requires the C-Nix backend");
    }
    devenv_nix_backend::backend::apply_remote_builders(&builders)
}

fn load_local_machine_secretspec(
    devenv_root: &Path,
    secret_settings: &SecretSettings,
) -> Result<Option<secretspec::Secrets>> {
    let Some(config) = secret_settings
        .secretspec
        .as_ref()
        .filter(|config| config.enable)
    else {
        return Ok(None);
    };
    let path = devenv_root.join("secretspec.toml");
    if !path.exists() {
        return Ok(None);
    }

    let mut secrets = secretspec::Secrets::load_from(&path)
        .map_err(|error| miette!("Failed to load secretspec configuration: {error}"))?;
    if let Some(provider) = &config.provider {
        secrets.set_provider(provider);
    }
    if let Some(profile) = &config.profile {
        secrets.set_profile(profile);
    }
    Ok(Some(secrets))
}

fn resolved_secret_bytes(
    name: &str,
    resolved: secretspec::ResolvedSecret,
) -> Result<SecretSlice<u8>> {
    match (resolved.value, resolved.path) {
        (Some(value), None) => Ok(SecretSlice::from(value.into_bytes())),
        (None, Some(path)) => std::fs::read(&path)
            .into_diagnostic()
            .wrap_err_with(|| format!("Failed to read temporary file for SecretSpec secret {name}"))
            .map(SecretSlice::from),
        _ => Err(miette!(
            "SecretSpec returned an invalid resolved value for secret {name:?}"
        )),
    }
}

fn should_resolve_opportunistic_cachix_token(
    secret_settings: &SecretSettings,
    needs_local_build_auth: bool,
    has_local_machine: bool,
    environment_has_token: bool,
) -> bool {
    needs_local_build_auth
        && has_local_machine
        && !environment_has_token
        && secret_settings
            .secretspec
            .as_ref()
            .is_some_and(|config| config.enable && config.cachix_auth_token.is_none())
}

/// Return the default nixos-images kexec tarball URL for the given system.
fn kexec_url(system: &str) -> Result<String> {
    let arch = match system {
        "x86_64-linux" => "x86_64-linux",
        "aarch64-linux" => "aarch64-linux",
        other => bail!(
            "No default kexec image for system '{other}'. \
             Only x86_64-linux and aarch64-linux are supported. \
             For other architectures, set `install.kexec.image` on the machine."
        ),
    };
    Ok(format!(
        "https://github.com/nix-community/nixos-images/releases/download/nixos-unstable/nixos-kexec-installer-noninteractive-{arch}.tar.gz"
    ))
}

/// Build the argv fragment for SSH options. OpenSSH uses the first obtained
/// value for most settings, so explicit machine options precede our defaults.
fn ssh_opts_argv(user_opts: &[String]) -> Vec<String> {
    let mut v = user_opts.to_vec();
    v.extend(DEFAULT_SSH_OPTS.iter().map(|s| s.to_string()));
    v
}

/// Force fail-closed host authentication and disable forwarding features for
/// every connection in an install that will transmit local file payloads.
fn sensitive_install_ssh_opts(user_opts: &[String]) -> Vec<String> {
    let mut v: Vec<String> = SENSITIVE_INSTALL_SSH_OPTS
        .iter()
        .map(|s| s.to_string())
        .collect();
    v.extend(user_opts.iter().cloned());
    v
}

/// Prevent workstation-side SecretSpec selectors from being forwarded by an
/// OpenSSH `SendEnv` rule. Target-side resolution must use only explicit
/// per-machine overrides or configuration native to the target.
fn clear_target_secretspec_local_env(cmd: &mut process::Command) {
    for &name in TARGET_SECRETSPEC_LOCAL_ENV {
        cmd.env_remove(name);
    }
}

/// Reject repeated machine names before any target interaction. Running two
/// destructive pipelines for the same machine is never meaningful, even when
/// concurrency is explicitly limited to one.
fn validate_unique_machine_names(names: &[String], operation: &str) -> Result<()> {
    let mut seen = HashSet::new();
    let mut duplicates = Vec::new();
    for name in names {
        if !seen.insert(name.as_str()) && !duplicates.iter().any(|item| item == name) {
            duplicates.push(name.clone());
        }
    }
    if !duplicates.is_empty() {
        bail!(
            "Duplicate machine name(s) in {operation} request: {}. Each machine may be named only once.",
            duplicates.join(", ")
        );
    }
    Ok(())
}

fn parse_ssh_port(input: &str, port: &str) -> Result<u16> {
    port.parse().map_err(|_| {
        miette!("target.host '{input}' has an invalid port: {port:?}. Expected a number 1-65535.")
    })
}

fn install_transmits_local_files(
    phases: &HashSet<InstallPhase>,
    has_encryption_keys: bool,
    has_extra_files: bool,
    has_bootstrap_secrets: bool,
) -> bool {
    (phases.contains(&InstallPhase::Disko) && has_encryption_keys)
        || (phases.contains(&InstallPhase::Install) && (has_extra_files || has_bootstrap_secrets))
}

/// Machine names are interpolated into bare Nix attr paths. Keep them to a
/// deliberately small set that cannot change attr-path or shell semantics.
fn validate_machine_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("Machine name cannot be empty");
    }
    let first = name.chars().next().expect("non-empty machine name");
    if !(first.is_ascii_alphabetic() || first == '_') {
        bail!(
            "Invalid machine name {name:?}: must start with a letter or underscore, \
             then only letters, digits, '_' or '-'."
        );
    }
    for c in name.chars() {
        if !(c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            bail!(
                "Invalid machine name {name:?}: contains '{c}'. \
                 Only letters, digits, '_' and '-' are allowed."
            );
        }
    }
    Ok(())
}

/// Kexec images are fetched by curl on the target. Limit overrides to plain
/// HTTP(S) URLs and reject characters with shell semantics.
fn validate_kexec_url(url: &str) -> Result<()> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!(
            "install.kexec.image {url:?} must be an http:// or https:// URL — \
             the kexec phase fetches it with curl on the target."
        );
    }
    for c in url.chars() {
        let ok = c.is_ascii_alphanumeric()
            || matches!(
                c,
                '-' | '.'
                    | '_'
                    | '~'
                    | ':'
                    | '/'
                    | '?'
                    | '#'
                    | '['
                    | ']'
                    | '@'
                    | '&'
                    | '+'
                    | ','
                    | '='
                    | '%'
            );
        if !ok {
            bail!(
                "install.kexec.image {url:?} contains character {c:?} which is \
                 not allowed in a URL used by the kexec phase."
            );
        }
    }
    Ok(())
}

/// POSIX single-quote a value interpolated into a remote shell command.
fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Build the privileged nix-darwin activation command. Remote macOS deploys
/// commonly log in as an administrator rather than root, so activation must
/// actually invoke the passwordless `sudo` that the user configured. Root
/// targets skip sudo, and both paths use an explicit nix-env discovered before
/// privilege escalation so sudo's restricted PATH cannot hide Nix.
fn nix_darwin_activation_script(toplevel: &Path) -> String {
    let toplevel = shell_quote(&toplevel.display().to_string());
    format!(
        "set -eu; p={toplevel}; \
         nix_env=$(command -v nix-env 2>/dev/null || true); \
         if [ -z \"$nix_env\" ]; then nix_env=/nix/var/nix/profiles/default/bin/nix-env; fi; \
         if [ ! -x \"$nix_env\" ]; then echo 'nix-env is not available on the target' >&2; exit 1; fi; \
         if [ \"$(id -u)\" -eq 0 ]; then \
           \"$nix_env\" --profile /nix/var/nix/profiles/system --set \"$p\" && \
             HOME=/var/root \"$p/activate\"; \
         else \
           sudo -H -- \"$nix_env\" --profile /nix/var/nix/profiles/system --set \"$p\" && \
             sudo -H -- /usr/bin/env HOME=/var/root \"$p/activate\"; \
         fi"
    )
}

/// Validate a configured file path written on the installer or below `/mnt`.
fn validate_target_file_path(path: &str) -> Result<()> {
    if !path.starts_with('/') || path == "/" {
        bail!("target file path {path:?} must be an absolute file path");
    }
    if path.chars().any(char::is_control) {
        bail!("target file path {path:?} cannot contain control characters");
    }
    if path.split('/').any(|component| component == "..") {
        bail!("target file path {path:?} cannot contain '..' components");
    }
    Ok(())
}

fn validate_file_owner(owner: &str) -> Result<()> {
    let Some((uid, gid)) = owner.split_once(':') else {
        bail!("file owner {owner:?} must use numeric uid:gid format");
    };
    if uid.is_empty()
        || gid.is_empty()
        || !uid.chars().all(|c| c.is_ascii_digit())
        || !gid.chars().all(|c| c.is_ascii_digit())
    {
        bail!("file owner {owner:?} must use numeric uid:gid format");
    }
    Ok(())
}

fn validate_file_mode(mode: &str) -> Result<()> {
    if !(3..=4).contains(&mode.len()) || !mode.chars().all(|c| matches!(c, '0'..='7')) {
        bail!("file mode {mode:?} must be a 3- or 4-digit octal mode");
    }
    Ok(())
}

/// Bootstrap credentials should not accidentally be installed with special,
/// executable, group-writable, or world-accessible permission bits. Group
/// read remains available for services that use a dedicated credentials
/// group (for example, 0640).
fn validate_secret_file_mode(mode: &str) -> Result<()> {
    validate_file_mode(mode)?;
    let parsed = u32::from_str_radix(mode, 8).expect("validated octal mode");
    if parsed & 0o7000 != 0 || parsed & 0o111 != 0 || parsed & 0o020 != 0 || parsed & 0o007 != 0 {
        bail!(
            "secret file mode {mode:?} is too permissive: special and execute bits, group write, and all permissions for other users are forbidden"
        );
    }
    Ok(())
}

/// Build the target-side receiver for one install-time file. The payload is
/// framed as `<decimal byte length>\n<raw bytes>`. It is written to a private
/// temporary file, checked for truncation, and atomically renamed over the
/// destination only after its metadata is correct.
fn install_file_receiver_script(
    allowed_root: &str,
    target: &str,
    mode: &str,
    owner: &str,
) -> String {
    let root = shell_quote(allowed_root);
    let target = shell_quote(target);
    let mode = shell_quote(mode);
    let owner = shell_quote(owner);
    format!(
        "set -eu; umask 077; \
         root={root}; dest={target}; dir=$(dirname -- \"$dest\"); \
         mkdir -p -- \"$dir\"; \
         resolved_root=$(realpath -e -- \"$root\"); \
         resolved_dir=$(realpath -e -- \"$dir\"); \
         if [ \"$resolved_root\" != / ]; then \
           case \"$resolved_dir/\" in \"$resolved_root\"/*) ;; \
             *) echo 'File destination escapes its allowed root' >&2; exit 1 ;; \
           esac; \
         fi; \
         tmp=$(mktemp -- \"$dir/.devenv-secret.XXXXXX\"); \
         cleanup() {{ if [ -n \"$tmp\" ]; then rm -f -- \"$tmp\"; fi; }}; \
         trap cleanup EXIT HUP INT TERM; \
         IFS= read -r expected; \
         case \"$expected\" in ''|*[!0-9]*) echo 'Invalid secret payload length' >&2; exit 1 ;; esac; \
         head -c \"$expected\" > \"$tmp\"; \
         actual=$(stat -c %s -- \"$tmp\"); \
         if [ \"$actual\" != \"$expected\" ]; then \
           echo 'Truncated secret payload' >&2; exit 1; \
         fi; \
         chmod -- {mode} \"$tmp\"; \
         chown -- {owner} \"$tmp\"; \
         sync -f \"$tmp\"; \
         mv -T -- \"$tmp\" \"$dest\"; \
         tmp=; \
         sync -f \"$dir\""
    )
}

/// Produce a self-contained SecretSpec manifest. Configuration inheritance is
/// flattened structurally on the workstation; provider access is deliberately
/// not performed here. Every requested entry is forced to `as_path`, allowing
/// the target receiver to copy exact bytes without placing a value on stdout.
/// Profiles, scopes, provider aliases, and declarations otherwise remain
/// intact so the target can apply its own native SecretSpec policy. The
/// receiver asks SecretSpec to resolve only the explicitly requested names.
fn target_secretspec_manifest(
    secretspec_path: &Path,
    profile_name: Option<&str>,
    secret_names: impl IntoIterator<Item = String>,
) -> Result<Vec<u8>> {
    // SecretSpec 0.21 keeps its TOML document type behind __private. We need
    // the document here to flatten inheritance and preserve native provider
    // policy while forcing only bootstrap references to file output.
    let mut config = secretspec::__private::Config::try_from(secretspec_path)
        .map_err(|e| miette!("Failed to load SecretSpec configuration: {e}"))?;
    if let Some(profile_name) = profile_name
        && !config.profiles.contains_key(profile_name)
    {
        let mut available: Vec<&str> = config.profiles.keys().map(String::as_str).collect();
        available.sort_unstable();
        return Err(miette!(
            "SecretSpec profile {profile_name:?} is not defined. Available profiles: {}",
            available.join(", ")
        ));
    }

    let mut missing = Vec::new();
    let mut names: Vec<String> = secret_names.into_iter().collect();
    names.sort();
    names.dedup();

    for name in names {
        let mut found = false;
        if let Some(profile_name) = profile_name {
            if let Some(secret) = config
                .profiles
                .get_mut(profile_name)
                .and_then(|profile| profile.secrets.get_mut(&name))
            {
                secret.as_path = Some(true);
                found = true;
            }
            if profile_name != "default"
                && let Some(secret) = config
                    .profiles
                    .get_mut("default")
                    .and_then(|profile| profile.secrets.get_mut(&name))
            {
                secret.as_path = Some(true);
                found = true;
            }
        } else {
            // With no explicit profile, SecretSpec chooses from target-local
            // configuration. Mark every declaration of the requested name so
            // any valid target-selected profile still returns a private path.
            for profile in config.profiles.values_mut() {
                if let Some(secret) = profile.secrets.get_mut(&name) {
                    secret.as_path = Some(true);
                    found = true;
                }
            }
        }
        if !found {
            missing.push(name);
        }
    }

    if !missing.is_empty() {
        if let Some(profile_name) = profile_name {
            bail!(
                "SecretSpec profile {profile_name:?} does not declare bootstrap secret(s): {}",
                missing.join(", ")
            );
        }
        bail!(
            "SecretSpec does not declare bootstrap secret(s) in any profile: {}",
            missing.join(", ")
        );
    }

    // Config::try_from has already merged project.extends. Removing only the
    // now-stale pointer makes the transferred manifest self-contained; all
    // native SecretSpec policy remains present.
    config.project.extends = None;
    let manifest = toml::to_string(&config)
        .into_diagnostic()
        .wrap_err("Failed to serialize target SecretSpec manifest")?;
    Ok(manifest.into_bytes())
}

/// Build the installer-side program for target-resolved secrets. Stdin carries
/// only a self-contained SecretSpec manifest, framed as `<length>\n<bytes>`. SecretSpec
/// writes each fetched value into a private temporary file below a controlled
/// TMPDIR; this script copies it to a same-directory temporary destination and
/// atomically renames it into the installed system.
fn target_secretspec_installer_script(
    allowed_root: &str,
    secretspec_bin: &Path,
    machine_name: &str,
    profile: Option<&str>,
    provider: Option<&str>,
    secrets: &[BootstrapSecret],
) -> String {
    let root = shell_quote(allowed_root);
    let resolver = shell_quote(&secretspec_bin.display().to_string());
    let reason = shell_quote(&format!("bootstrap machines.{machine_name}"));
    let profile_arg = profile
        .map(|value| format!(" --profile {}", shell_quote(value)))
        .unwrap_or_default();
    let mut script = format!(
        "set -eu; ulimit -c 0; umask 077; \
         root={root}; resolver={resolver}; \
         PATH=$(dirname -- \"$resolver\"):$PATH; export PATH; \
         work=$(mktemp -d /tmp/devenv-secretspec.XXXXXX); \
         manifest=\"$work/secretspec.toml\"; tmp=; resolved=; \
         cleanup() {{ \
           if [ -n \"$tmp\" ]; then rm -f -- \"$tmp\"; fi; \
           if [ -n \"$resolved\" ]; then \
             case \"$resolved\" in \"$work\"/*) rm -f -- \"$resolved\" ;; esac; \
           fi; \
           if [ -n \"$work\" ]; then rm -rf -- \"$work\"; fi; \
         }}; \
         trap cleanup EXIT HUP INT TERM; \
         IFS= read -r expected; \
         case \"$expected\" in ''|*[!0-9]*) echo 'Invalid SecretSpec manifest length' >&2; exit 1 ;; esac; \
         head -c \"$expected\" > \"$manifest\"; \
         actual=$(stat -c %s -- \"$manifest\"); \
         if [ \"$actual\" != \"$expected\" ]; then \
           echo 'Truncated SecretSpec manifest' >&2; exit 1; \
         fi; \
         resolved_root=$(realpath -e -- \"$root\"); \
         export TMPDIR=\"$work\"; "
    );

    for secret in secrets {
        let name = shell_quote(&secret.secret);
        let dest = shell_quote(&format!("{allowed_root}{}", secret.target));
        let mode = shell_quote(&secret.mode);
        let owner = shell_quote(&secret.owner);
        let provider_arg = provider
            .map(|value| format!(" --provider {}", shell_quote(value)))
            .unwrap_or_default();
        script.push_str(&format!(
            "resolved=$(\"$resolver\" --file \"$manifest\" --reason {reason} \
               get {name}{profile_arg}{provider_arg}); \
             resolved=$(realpath -e -- \"$resolved\"); \
             case \"$resolved\" in \"$work\"/*) ;; \
               *) echo 'SecretSpec returned a file outside its private directory' >&2; exit 1 ;; \
             esac; \
             if [ ! -f \"$resolved\" ]; then echo 'SecretSpec did not return a regular file' >&2; exit 1; fi; \
             dest={dest}; dir=$(dirname -- \"$dest\"); mkdir -p -- \"$dir\"; \
             resolved_dir=$(realpath -e -- \"$dir\"); \
             case \"$resolved_dir/\" in \"$resolved_root\"/*) ;; \
               *) echo 'Secret destination escapes the installed system' >&2; exit 1 ;; \
             esac; \
             tmp=$(mktemp -- \"$dir/.devenv-secret.XXXXXX\"); \
             expected_value=$(stat -c %s -- \"$resolved\"); \
             cp -- \"$resolved\" \"$tmp\"; \
             actual_value=$(stat -c %s -- \"$tmp\"); \
             if [ \"$actual_value\" != \"$expected_value\" ]; then echo 'Truncated secret copy' >&2; exit 1; fi; \
             rm -f -- \"$resolved\"; resolved=; \
             chmod -- {mode} \"$tmp\"; chown -- {owner} \"$tmp\"; \
             sync -f \"$tmp\"; mv -T -- \"$tmp\" \"$dest\"; tmp=; sync -f \"$dir\"; "
        ));
    }

    script.push_str("rm -rf -- \"$work\"; work=; trap - EXIT HUP INT TERM");
    script
}

/// Build the `NIX_SSHOPTS` env var value used by `nix copy`. Nix parses this
/// as a shell-style word list, so preserve every argv token's boundary.
fn nix_ssh_opts_env(user_opts: &[String]) -> String {
    // Nix waits for this local command to signal that SSH is connected. Pin
    // both settings before the install policy and configured options because
    // OpenSSH uses the first value. Direct SSH commands retain the policy's
    // PermitLocalCommand=no; only Nix's fixed handshake is allowed here.
    [
        "-o",
        "PermitLocalCommand=yes",
        "-o",
        "LocalCommand=echo started",
    ]
    .into_iter()
    .map(String::from)
    .chain(ssh_opts_argv(user_opts))
    .map(|token| shell_quote(&token))
    .collect::<Vec<_>>()
    .join(" ")
}

/// One row in the `devenv machines info` table. Columns follow the
/// user-facing vocabulary of `machines.<name>` so the table doubles as a
/// quick schema reference.
#[derive(Table)]
struct MachineInfoRow {
    #[table(title = "Name")]
    name: String,
    #[table(title = "System")]
    system: String,
    #[table(title = "Target")]
    target: String,
    #[table(title = "Roles")]
    roles: String,
}

/// Render the role list for a machine into a comma-separated string,
/// matching the schema attribute names exactly.
fn format_roles(m: &MachineMeta) -> String {
    let mut roles = Vec::with_capacity(3);
    if m.has_nixos {
        roles.push("nixos");
    }
    if m.has_nix_darwin {
        roles.push("nix-darwin");
    }
    if m.has_home_manager {
        roles.push("home-manager");
    }
    if roles.is_empty() {
        "(none)".to_string()
    } else {
        roles.join(", ")
    }
}

impl Devenv {
    pub async fn machines_images_list(&self, name: Option<&str>) -> Result<String> {
        let meta = self.load_machines_meta().await?;
        if let Some(name) = name
            && !meta.contains_key(name)
        {
            bail!("Unknown machine: {name}");
        }
        let mut output = String::from("Machine\tSystem\tImage\n");
        let mut count = 0;
        for (machine_name, machine) in &meta {
            if name.is_some_and(|name| name != machine_name) {
                continue;
            }
            for system in &machine.systems {
                for image in &machine.image_formats {
                    output.push_str(&format!("{machine_name}\t{system}\t{image}\n"));
                    count += 1;
                }
            }
        }
        if count == 0 {
            return Ok("No machine images configured.\n".to_owned());
        }
        Ok(output)
    }

    pub async fn machines_images_build(
        &self,
        name: Option<&str>,
        system: Option<&str>,
        image: Option<&str>,
    ) -> Result<String> {
        let meta = self.load_machines_meta().await?;
        let selected = select_machine_images(&meta, name, system, image)?;
        let attributes: Vec<_> = selected
            .iter()
            .map(|(name, system, image)| format!("machines.{name}.build.images.{system}.{image}"))
            .collect();
        let outputs = self.build(&attributes).await?;
        Ok(outputs
            .into_iter()
            .map(|(attribute, path)| format!("{attribute}\t{}\n", path.display()))
            .collect())
    }

    pub async fn machines_info(&self, names: &[String]) -> Result<String> {
        let meta = self.load_machines_meta().await?;

        // Resolve the working set. With no explicit names, show every
        // machine. With explicit names, validate each one up front so a
        // typo produces the same "Unknown machine(s)" error shape as
        // `deploy`.
        let working_set: Vec<&str> = if names.is_empty() {
            meta.keys().map(String::as_str).collect()
        } else {
            let mut missing: Vec<&str> = Vec::new();
            for name in names {
                if !meta.contains_key(name) {
                    missing.push(name.as_str());
                }
            }
            if !missing.is_empty() {
                let available: Vec<String> = meta.keys().cloned().collect();
                let available_str = if available.is_empty() {
                    "(none defined in devenv.nix)".to_string()
                } else {
                    available.join(", ")
                };
                bail!(
                    "Unknown machine(s): {}. Available: {}",
                    missing.join(", "),
                    available_str
                );
            }
            names.iter().map(String::as_str).collect()
        };

        if working_set.is_empty() {
            return Ok("No machines defined in devenv.nix.\n".to_string());
        }

        let rows: Vec<MachineInfoRow> = working_set
            .into_iter()
            .map(|name| {
                let m = &meta[name];
                MachineInfoRow {
                    name: name.to_string(),
                    system: m.system.clone().unwrap_or_else(|| m.systems.join(", ")),
                    target: m
                        .target
                        .host
                        .clone()
                        .unwrap_or_else(|| "(no target)".to_string()),
                    roles: format_roles(m),
                }
            })
            .collect();

        let table = rows
            .with_title()
            .table()
            .display()
            .map_err(|e| miette!("Failed to format machines info table: {e}"))?;
        Ok(format!("{table}\n"))
    }

    pub async fn machines_install(
        &self,
        names: &[String],
        max_concurrent: Option<usize>,
        phases: &HashSet<InstallPhase>,
        disko_mode: DiskoMode,
        use_machines_as_builders: bool,
    ) -> Result<()> {
        validate_unique_machine_names(names, "install")?;
        let meta = self.load_machines_meta().await?;

        // Validate names
        let mut missing: Vec<&str> = Vec::new();
        for name in names {
            if !meta.contains_key(name) {
                missing.push(name.as_str());
            }
        }
        if !missing.is_empty() {
            let available: Vec<String> = meta.keys().cloned().collect();
            let available_str = if available.is_empty() {
                "(none defined in devenv.nix)".to_string()
            } else {
                available.join(", ")
            };
            bail!(
                "Unknown machine(s): {}. Available: {}",
                missing.join(", "),
                available_str
            );
        }

        // Per-machine validation: install only applies to NixOS roles
        // over SSH. Catch configuration mistakes before starting any work.
        for name in names {
            let m = &meta[name];
            if !m.image_formats.is_empty() {
                bail!(
                    "machines.{name} defines cloud images; build with `devenv machines images build {name}` and launch through the cloud provider instead of machines install"
                );
            }
            if !m.has_nixos {
                bail!(
                    "machines.{name} does not have a `nixos` module set. \
                     `devenv machines install` only applies to NixOS machines. \
                     Use `devenv machines deploy` for home-manager and nix-darwin."
                );
            }
            if m.target.host.is_none() {
                bail!(
                    "machines.{name} does not have `target.host` set. \
                     `devenv machines install` always operates over SSH."
                );
            }

            if phases.contains(&InstallPhase::Install) {
                for (target, file) in &m.extra_files {
                    validate_target_file_path(target).wrap_err_with(|| {
                        format!("Invalid machines.{name}.install.extraFiles target")
                    })?;
                    validate_file_owner(&file.owner).wrap_err_with(|| {
                        format!("Invalid owner for machines.{name}.install.extraFiles.{target:?}")
                    })?;
                    validate_file_mode(&file.mode).wrap_err_with(|| {
                        format!("Invalid mode for machines.{name}.install.extraFiles.{target:?}")
                    })?;
                }
                for secret in &m.bootstrap_secrets {
                    validate_target_file_path(&secret.target).wrap_err_with(|| {
                        format!("Invalid machines.{name}.install.secrets target")
                    })?;
                    validate_file_owner(&secret.owner).wrap_err_with(|| {
                        format!(
                            "Invalid owner for machines.{name}.install.secrets.{:?}",
                            secret.target
                        )
                    })?;
                    validate_secret_file_mode(&secret.mode).wrap_err_with(|| {
                        format!(
                            "Invalid mode for machines.{name}.install.secrets.{:?}",
                            secret.target
                        )
                    })?;
                }
            }
            if phases.contains(&InstallPhase::Disko) {
                for target in m.encryption_keys.keys() {
                    validate_target_file_path(target).wrap_err_with(|| {
                        format!("Invalid machines.{name}.install.encryptionKeys target")
                    })?;
                }
            }
        }

        // Read every local payload before starting any per-machine job so a
        // missing or unreadable file fails before preflight, kexec, or disko
        // touches a target. SecretSlice keeps potentially sensitive key and
        // configuration bytes out of debug output and core dumps.
        let mut install_file_values = InstallFileValues::new();
        for name in names {
            let machine = &meta[name];
            let sources = machine
                .extra_files
                .values()
                .filter(|_| phases.contains(&InstallPhase::Install))
                .map(|file| (&file.source, "extra file"))
                .chain(
                    machine
                        .encryption_keys
                        .values()
                        .filter(|_| phases.contains(&InstallPhase::Disko))
                        .map(|source| (source, "encryption key")),
                );
            for (source, kind) in sources {
                if install_file_values.contains_key(source) {
                    continue;
                }
                let contents = tokio::fs::read(source)
                    .await
                    .into_diagnostic()
                    .wrap_err_with(|| {
                        format!("Failed to read {kind} {source:?} for machines.{name}")
                    })?;
                install_file_values.insert(source.clone(), SecretSlice::from(contents));
            }
        }

        // Prepare every bootstrap input before starting any per-machine job.
        // Local machines resolve values now. Target machines receive only a
        // self-contained manifest and do not contact the local provider.
        let mut bootstrap_values = HashMap::new();
        let mut target_manifests = TargetBootstrapManifests::new();
        let has_local_machine = names
            .iter()
            .any(|name| meta[name].secretspec.execution == SecretspecExecution::Local);
        let needs_local_build_auth =
            phases.contains(&InstallPhase::Disko) || phases.contains(&InstallPhase::Install);
        let mut local_secret_references: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if phases.contains(&InstallPhase::Install) {
            for name in names {
                let machine = &meta[name];
                if machine.secretspec.execution != SecretspecExecution::Local {
                    continue;
                }
                for secret in &machine.bootstrap_secrets {
                    local_secret_references
                        .entry(secret.secret.clone())
                        .or_default()
                        .push(format!(
                            "machines.{name}.install.secrets.{:?} references {:?}",
                            secret.target, secret.secret
                        ));
                }
            }
        }

        // The project token is deliberately opportunistic when the setting is
        // omitted. An environment token wins without loading SecretSpec, while
        // explicit true/string settings were already handled by the built-in
        // Cachix manifest during Devenv construction.
        let resolve_project_cachix_token = should_resolve_opportunistic_cachix_token(
            &self.options.secret_settings,
            needs_local_build_auth,
            has_local_machine,
            env::var(CACHIX_AUTH_TOKEN_ENV).is_ok_and(|token| !token.is_empty()),
        );

        let mut requested_names: BTreeSet<String> =
            local_secret_references.keys().cloned().collect();
        if resolve_project_cachix_token {
            requested_names.insert(CACHIX_AUTH_TOKEN_ENV.to_string());
        }

        // Resolve exactly what this install consumes. `resolve_named` includes
        // composition dependencies but does not validate or contact providers
        // for unrelated declarations in the active profile.
        if !requested_names.is_empty() {
            let mut secrets =
                load_local_machine_secretspec(&self.devenv_root, &self.options.secret_settings)?;
            if secrets.is_none() && !local_secret_references.is_empty() {
                bail!("Local machine bootstrap secrets require an enabled secretspec.toml");
            }

            if let Some(secrets) = secrets.as_mut() {
                let mut resolved_values = HashMap::new();
                let mut missing_required = Vec::new();
                let mut undeclared_references = Vec::new();

                for secret_name in requested_names {
                    match secrets.resolve_named(&secret_name).map_err(|error| {
                        miette!("Failed to resolve SecretSpec secret {secret_name:?}: {error}")
                    })? {
                        secretspec::NamedResolution::Resolved(resolved) => {
                            resolved_values.insert(
                                secret_name.clone(),
                                resolved_secret_bytes(&secret_name, resolved)?,
                            );
                        }
                        secretspec::NamedResolution::Missing { .. } => {
                            if local_secret_references.contains_key(&secret_name) {
                                missing_required.push(secret_name);
                            }
                        }
                        secretspec::NamedResolution::Undeclared => {
                            if let Some(references) = local_secret_references.get(&secret_name) {
                                undeclared_references.extend(references.iter().cloned());
                            }
                            // An omitted Cachix setting means "use it if this
                            // project declares it", so undeclared is expected.
                        }
                    }
                }

                if !undeclared_references.is_empty() {
                    bail!(
                        "SecretSpec did not resolve {} bootstrap secret reference(s):\n- {}",
                        undeclared_references.len(),
                        undeclared_references.join("\n- ")
                    );
                }
                if !missing_required.is_empty() {
                    missing_required.sort();
                    missing_required.dedup();
                    let config = self.options.secret_settings.secretspec.as_ref();
                    return Err(super::SecretsNeedPrompting {
                        provider: config.and_then(|config| config.provider.clone()),
                        profile: config.and_then(|config| config.profile.clone()),
                        missing: missing_required,
                        source: super::SecretsPromptSource::Project,
                    }
                    .into());
                }

                if resolve_project_cachix_token
                    && let Some(token) = resolved_values.get(CACHIX_AUTH_TOKEN_ENV)
                {
                    let token = String::from_utf8(token.expose_secret().to_vec())
                        .into_diagnostic()
                        .wrap_err("SecretSpec CACHIX_AUTH_TOKEN is not valid UTF-8")?;
                    if !token.is_empty() {
                        self.cachix_manager.set_auth_token_override(Some(token));
                    }
                }

                for secret_name in local_secret_references.keys() {
                    let value = resolved_values.remove(secret_name).ok_or_else(|| {
                        miette!("SecretSpec did not resolve bootstrap secret {secret_name:?}")
                    })?;
                    bootstrap_values.insert(secret_name.clone(), value);
                }
            }
        }

        if phases.contains(&InstallPhase::Install) {
            let manifest_path = self.devenv_root.join("secretspec.toml");
            for name in names {
                let machine = &meta[name];
                if machine.bootstrap_secrets.is_empty()
                    || machine.secretspec.execution != SecretspecExecution::Target
                {
                    continue;
                }
                if !manifest_path.exists() {
                    bail!(
                        "machines.{name} uses target-side SecretSpec resolution, but {} does not exist",
                        manifest_path.display()
                    );
                }
                let manifest = target_secretspec_manifest(
                    &manifest_path,
                    machine.secretspec.profile.as_deref(),
                    machine
                        .bootstrap_secrets
                        .iter()
                        .map(|secret| secret.secret.clone()),
                )
                .wrap_err_with(|| format!("Invalid target SecretSpec setup for machines.{name}"))?;
                target_manifests.insert(name.clone(), SecretSlice::from(manifest));
            }
        }

        // An install target stops being a usable builder as soon as its job
        // kexecs. Exclude the entire working set before any concurrent build
        // can be dispatched to a machine that another job is replacing.
        if use_machines_as_builders {
            let install_targets = selected_host_identities(&meta, names)?;
            configure_remote_builders(self, &meta, &install_targets)?;
        }

        let concurrency = max_concurrent
            .unwrap_or(names.len())
            .max(1)
            .min(names.len());

        let jobs = names.iter().map(|name| {
            let machine = &meta[name];
            let bootstrap_values = &bootstrap_values;
            let target_manifests = &target_manifests;
            let install_file_values = &install_file_values;
            let target_label = machine.target.host.as_deref().unwrap_or("(no target)");
            let activity = activity!(
                INFO,
                operation,
                format!("Installing {name} ({target_label})")
            );
            async move {
                let outcome = async {
                    self.install_one_machine(
                        name,
                        machine,
                        phases,
                        disko_mode,
                        bootstrap_values,
                        target_manifests,
                        install_file_values,
                    )
                    .await
                }
                .in_activity(&activity)
                .await;
                if outcome.is_err() {
                    activity.fail();
                }
                (name.clone(), outcome)
            }
        });

        let results: Vec<(String, Result<()>)> = futures::stream::iter(jobs)
            .buffer_unordered(concurrency)
            .collect()
            .await;

        let failures: Vec<(String, miette::Report)> = results
            .into_iter()
            .filter_map(|(n, r)| r.err().map(|e| (n, e)))
            .collect();

        if !failures.is_empty() {
            let details = failures
                .iter()
                .map(|(n, e)| format!("- {n}: {e}"))
                .collect::<Vec<_>>()
                .join("\n");
            bail!(
                "{} machine(s) failed to install:\n{}",
                failures.len(),
                details
            );
        }

        Ok(())
    }

    // ── Install pipeline ─────────────────────────────────────────────

    async fn install_one_machine(
        &self,
        name: &str,
        machine: &MachineMeta,
        phases: &HashSet<InstallPhase>,
        disko_mode: DiskoMode,
        bootstrap_values: &BootstrapValues,
        target_manifests: &TargetBootstrapManifests,
        install_file_values: &InstallFileValues,
    ) -> Result<()> {
        let host = machine
            .target
            .host
            .as_deref()
            .expect("validated in machines_install");
        let pre_kexec_target = SshTarget::parse(host)?;
        // A machine that will receive any local file payload must use pinned
        // host identity verification from the very first connection. Both
        // encryptionKeys and extraFiles commonly contain credentials, so they
        // get the same policy as SecretSpec bootstrap values.
        let transmits_local_files = install_transmits_local_files(
            phases,
            !machine.encryption_keys.is_empty(),
            !machine.extra_files.is_empty(),
            !machine.bootstrap_secrets.is_empty(),
        );
        let ssh_opts = if transmits_local_files {
            sensitive_install_ssh_opts(&machine.target.ssh_opts)
        } else {
            machine.target.ssh_opts.clone()
        };

        // Preflight: probe the target before any destructive work. The
        // probe is lightweight (one SSH round-trip) and catches the most
        // common misconfiguration — not running as root — before kexec
        // wipes the boot environment. Only runs when kexec is in the
        // phase set (if the user is resuming from a later phase, the
        // target is already in installer state and the probe is moot).
        if phases.contains(&InstallPhase::Kexec) {
            let act = activity!(INFO, operation, "Preflight check");
            async {
                self.install_preflight(name, &pre_kexec_target, &ssh_opts)
                    .await
            }
            .in_activity(&act)
            .await?;
        }

        // Phase 1: kexec (uses the pre-kexec target; after kexec the port
        // may change if install.kexec.postSshPort is set).
        if phases.contains(&InstallPhase::Kexec) {
            let act = activity!(INFO, operation, "kexec");
            async {
                self.install_kexec(name, &pre_kexec_target, &ssh_opts, machine)
                    .await
            }
            .in_activity(&act)
            .await?;
        }

        // After kexec, use the post-kexec target (may differ in port).
        let target = match machine.kexec_post_ssh_port {
            Some(port) => SshTarget {
                port: Some(port),
                ..pre_kexec_target
            },
            None => pre_kexec_target,
        };

        // Phase 2: facter
        if phases.contains(&InstallPhase::Facter) {
            let act = activity!(INFO, operation, "Probing hardware (nixos-facter)");
            async { self.install_facter(name, &target, &ssh_opts).await }
                .in_activity(&act)
                .await?;
        }

        // `nixos-install --no-root-password` must not create a system with no
        // usable root authentication. The check runs after facter because the
        // evaluated NixOS configuration may consume its freshly written report,
        // but before encryption keys or disko can touch the target.
        if phases.contains(&InstallPhase::Install) || phases.contains(&InstallPhase::Disko) {
            let check = self.load_machine_install_check(name).await?;
            if phases.contains(&InstallPhase::Disko) && !check.has_disko {
                bail!(
                    "machines.{name}: refusing to install. Its NixOS configuration does not \
                     include disko, which `devenv machines install` uses to partition disks."
                );
            }
            if phases.contains(&InstallPhase::Install) && !check.has_root_auth {
                bail!(
                    "machines.{name}: refusing to install. The NixOS config \
                     declares no authentication for root, and `nixos-install` \
                     runs with `--no-root-password`, so the target would boot \
                     locked out. Set one of:\n\
                     \x20 - users.users.root.openssh.authorizedKeys.keys\n\
                     \x20 - users.users.root.openssh.authorizedKeys.keyFiles\n\
                     \x20 - users.users.root.hashedPassword\n\
                     \x20 - users.users.root.hashedPasswordFile\n\
                     \x20 - users.users.root.initialHashedPassword"
                );
            }
        }

        // Realise the complete replacement before any disk mutation. Keep the
        // exact output: install must not evaluate or build a different system
        // after disko has already erased the old one. Hardware discovery above
        // may be needed to evaluate this closure on a first installation.
        let installed_toplevel = if phases.contains(&InstallPhase::Install) {
            let act = activity!(INFO, operation, "Building replacement NixOS system");
            Some(
                async { self.build_machine_role(name, "nixos").await }
                    .in_activity(&act)
                    .await?,
            )
        } else {
            None
        };

        // Encryption keys are dropped onto the installer BEFORE disko runs
        // so LUKS layouts with `passwordFile` can reference them.
        if phases.contains(&InstallPhase::Disko) && !machine.encryption_keys.is_empty() {
            let act = activity!(INFO, operation, "Copying encryption keys");
            async {
                self.install_encryption_keys(
                    &target,
                    &ssh_opts,
                    &machine.encryption_keys,
                    install_file_values,
                )
                .await
            }
            .in_activity(&act)
            .await?;
        }

        // Phase 3: disko
        if phases.contains(&InstallPhase::Disko) {
            let act = activity!(INFO, operation, "Partitioning (disko)");
            async {
                self.install_disko(name, &target, &ssh_opts, disko_mode)
                    .await
            }
            .in_activity(&act)
            .await?;
        }

        // Phase 4: install
        if let Some(toplevel) = &installed_toplevel {
            let act = activity!(INFO, operation, "Installing NixOS");
            async { self.install_nixos(name, &target, &ssh_opts, toplevel).await }
                .in_activity(&act)
                .await?;
        }

        // `nixos-install` invokes `switch-to-configuration boot`, whose boot
        // action deliberately returns before activation scripts run. Stage
        // bootstrap payloads after it finishes so the installer cannot
        // overwrite them and they are present for the first real boot.
        if phases.contains(&InstallPhase::Install) && !machine.extra_files.is_empty() {
            let act = activity!(INFO, operation, "Copying extra files");
            async {
                self.install_extra_files(
                    &target,
                    &ssh_opts,
                    &machine.extra_files,
                    install_file_values,
                )
                .await
            }
            .in_activity(&act)
            .await?;
        }

        if phases.contains(&InstallPhase::Install) && !machine.bootstrap_secrets.is_empty() {
            match machine.secretspec.execution {
                SecretspecExecution::Local => {
                    let act = activity!(INFO, operation, "Copying SecretSpec bootstrap secrets");
                    async {
                        self.install_bootstrap_secrets(
                            name,
                            &target,
                            &ssh_opts,
                            &machine.bootstrap_secrets,
                            bootstrap_values,
                        )
                        .await
                    }
                    .in_activity(&act)
                    .await?;
                }
                SecretspecExecution::Target => {
                    let act = activity!(
                        INFO,
                        operation,
                        "Resolving SecretSpec bootstrap secrets on target"
                    );
                    let toplevel = installed_toplevel
                        .as_ref()
                        .expect("the install phase produced a NixOS toplevel");
                    let manifest = target_manifests
                        .get(name)
                        .expect("target manifest prepared before machine jobs");
                    async {
                        self.install_target_bootstrap_secrets(
                            name,
                            &target,
                            &ssh_opts,
                            TargetBootstrapInstall {
                                secrets: &machine.bootstrap_secrets,
                                settings: &machine.secretspec,
                                toplevel,
                                manifest,
                            },
                        )
                        .await
                    }
                    .in_activity(&act)
                    .await?;
                }
            }
        }

        if phases.contains(&InstallPhase::Install) && machine.copy_host_keys {
            let act = activity!(INFO, operation, "Copying SSH host keys");
            async { self.install_copy_host_keys(&target, &ssh_opts).await }
                .in_activity(&act)
                .await?;
        }

        // Phase 5: reboot
        if phases.contains(&InstallPhase::Reboot) {
            let act = activity!(INFO, operation, "Rebooting");
            async { self.install_reboot(&target, &ssh_opts).await }
                .in_activity(&act)
                .await?;
        }

        Ok(())
    }

    /// Preflight probe: run a single SSH command that checks key
    /// prerequisites on the target before any destructive work begins.
    async fn install_preflight(
        &self,
        name: &str,
        target: &SshTarget,
        ssh_opts: &[String],
    ) -> Result<()> {
        // Single script that outputs key=value lines. Avoids multiple
        // SSH round-trips.
        let probe_script = r#"
            echo "user=$(id -u)"
            echo "has_tar=$(command -v tar >/dev/null 2>&1 && echo 1 || echo 0)"
            echo "has_curl=$(command -v curl >/dev/null 2>&1 && echo 1 || echo 0)"
        "#;

        let output = self
            .ssh_run_capture(target, ssh_opts, probe_script)
            .await
            .wrap_err_with(|| {
                format!(
                    "Preflight probe failed on machines.{name} — \
                     is root SSH enabled and TCP 22 reachable?"
                )
            })?;

        let facts = HostFacts::parse(&output);

        match facts.uid {
            None => bail!(
                "machines.{name}: preflight probe did not return a `user=` line. \
                 The SSH command ran but produced unexpected output, so devenv \
                 cannot confirm the target is in a safe state. Re-check SSH \
                 connectivity and that the remote shell allows `id -u`."
            ),
            Some(uid) if uid != 0 => bail!(
                "machines.{name}: install requires root SSH access, but the \
                 current user on the target has uid {uid}. Either SSH in as \
                 root or configure root login on the target."
            ),
            Some(_) => {}
        }
        if !facts.has_tar {
            bail!(
                "machines.{name}: `tar` is not available on the target. \
                 The kexec phase needs tar to extract the installer tarball."
            );
        }
        if !facts.has_curl {
            bail!(
                "machines.{name}: `curl` is not available on the target. \
                 The kexec phase needs curl to download the installer tarball."
            );
        }

        Ok(())
    }

    /// Phase 1: kexec into the NixOS installer on the target.
    ///
    /// Downloads the nixos-images kexec tarball for the machine's system,
    /// extracts it, and runs `kexec`. After kexec, polls SSH until the
    /// installer comes up (or a timeout expires).
    async fn install_kexec(
        &self,
        name: &str,
        target: &SshTarget,
        ssh_opts: &[String],
        machine: &MachineMeta,
    ) -> Result<()> {
        let url = match &machine.kexec_image {
            Some(custom) => {
                validate_kexec_url(custom)
                    .wrap_err_with(|| format!("install.kexec.image on machines.{name}"))?;
                custom.clone()
            }
            None => kexec_url(machine.deployment_system(name)?)?,
        };
        let previous_boot_id = self
            .ssh_read_boot_id(target, ssh_opts)
            .await
            .wrap_err_with(|| format!("Failed to read the pre-kexec boot ID on machines.{name}"))?;
        let url_q = shell_quote(&url);
        let script = format!(
            "set -euo pipefail && \
             curl --fail -L {url_q} | tar xzf - -C /root && \
             /root/kexec/run"
        );
        self.ssh_run(target, ssh_opts, &script)
            .await
            .wrap_err_with(|| {
                format!("kexec failed on machines.{name} — is root SSH enabled and the target reachable?")
            })?;

        // The upstream nixos-images script schedules kexec several seconds in
        // the background, so an immediate successful SSH connection can still
        // be the old OS. Require a different kernel boot ID before treating the
        // installer as ready. If install.kexec.postSshPort is set, probe there.
        let wait_target = match machine.kexec_post_ssh_port {
            Some(port) => SshTarget {
                port: Some(port),
                ..target.clone()
            },
            None => target.clone(),
        };
        self.ssh_wait_for_boot_change(&wait_target, ssh_opts, &previous_boot_id, 300, false)
            .await
            .wrap_err_with(|| {
                format!(
                    "Timed out waiting for machines.{name} to boot the kexec installer. \
                 If the target got a new IP from DHCP, update target.host and re-run."
                )
            })?;

        Ok(())
    }

    /// Phase 2: probe hardware via nixos-facter on the kexec'd installer.
    ///
    /// Writes the JSON report to `.machines/<name>/facter.json` in the
    /// project root and stages it with `git add --intent-to-add`.
    async fn install_facter(
        &self,
        name: &str,
        target: &SshTarget,
        ssh_opts: &[String],
    ) -> Result<()> {
        let json = self
            .ssh_run_capture(target, ssh_opts, NIXOS_FACTER_COMMAND)
            .await
            .wrap_err_with(|| {
                format!("nixos-facter failed on machines.{name} — is the NixOS installer running?")
            })?;

        // Write report to .machines/<name>/facter.json
        let machines_dir = self.devenv_root.join(".machines").join(name);
        tokio::fs::create_dir_all(&machines_dir)
            .await
            .into_diagnostic()?;
        let facter_path = machines_dir.join("facter.json");
        tokio::fs::write(&facter_path, &json)
            .await
            .into_diagnostic()?;

        // Stage with git add --intent-to-add so the file is tracked
        let status = process::Command::new("git")
            .arg("add")
            .arg("--intent-to-add")
            .arg(&facter_path)
            .current_dir(&self.devenv_root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .into_diagnostic()?;
        if !status.success() {
            // Non-fatal: the file is written, just not staged. The user
            // can `git add` manually.
            tracing::warn!(
                "git add --intent-to-add {} exited with {status}",
                facter_path.display()
            );
        }

        Ok(())
    }

    /// Phase 3: partition and format disks via disko.
    async fn install_disko(
        &self,
        name: &str,
        target: &SshTarget,
        ssh_opts: &[String],
        mode: DiskoMode,
    ) -> Result<()> {
        let role = match mode {
            DiskoMode::Disko => "diskoScript",
            DiskoMode::Format => "diskoFormatScript",
            DiskoMode::Mount => "diskoMountScript",
        };
        let disko_script = self.build_machine_role(name, role).await?;
        self.nix_copy(target, &disko_script, ssh_opts)
            .await
            .wrap_err("Failed to copy disko script to target")?;
        let disko_str = disko_script.display().to_string();
        self.ssh_run(target, ssh_opts, &disko_str)
            .await
            .wrap_err_with(|| format!("disko partitioning failed on machines.{name}"))?;
        Ok(())
    }

    /// Phase 4: copy the NixOS toplevel and run nixos-install.
    async fn install_nixos(
        &self,
        name: &str,
        target: &SshTarget,
        ssh_opts: &[String],
        toplevel: &Path,
    ) -> Result<()> {
        self.nix_copy(target, toplevel, ssh_opts)
            .await
            .wrap_err("Failed to copy NixOS closure to target")?;
        let toplevel_str = toplevel.display().to_string();
        let script =
            format!("nixos-install --system {toplevel_str} --no-root-password --no-channel-copy");
        self.ssh_run(target, ssh_opts, &script)
            .await
            .wrap_err_with(|| format!("nixos-install failed on machines.{name}"))?;
        Ok(())
    }

    /// Copy encryption keyfiles to the installer BEFORE disko runs, so LUKS
    /// layouts with `passwordFile` can unlock during partitioning.
    async fn install_encryption_keys(
        &self,
        target: &SshTarget,
        ssh_opts: &[String],
        keys: &BTreeMap<String, String>,
        install_file_values: &InstallFileValues,
    ) -> Result<()> {
        for (target_path, local_source) in keys {
            let contents = install_file_values.get(local_source).ok_or_else(|| {
                miette!("Encryption key {local_source:?} was not prepared before installation")
            })?;
            self.stream_install_file(
                target,
                ssh_opts,
                "/",
                target_path,
                "0600",
                "0:0",
                contents.expose_secret(),
                &format!("encryption key at {target_path}"),
            )
            .await?;
        }
        Ok(())
    }

    /// Copy extra files to the installed system (mounted at /mnt) after
    /// `nixos-install` but before reboot.
    async fn install_extra_files(
        &self,
        target: &SshTarget,
        ssh_opts: &[String],
        files: &BTreeMap<String, ExtraFile>,
        install_file_values: &InstallFileValues,
    ) -> Result<()> {
        for (target_path, file) in files {
            let contents = install_file_values.get(&file.source).ok_or_else(|| {
                miette!(
                    "Extra file {:?} was not prepared before installation",
                    file.source
                )
            })?;
            // Write below /mnt since the installed system is mounted there.
            let mnt_path = format!("/mnt{target_path}");
            self.stream_install_file(
                target,
                ssh_opts,
                "/mnt",
                &mnt_path,
                &file.mode,
                &file.owner,
                contents.expose_secret(),
                &format!("extra file at {target_path}"),
            )
            .await?;
        }
        Ok(())
    }

    /// Materialize SecretSpec values in the installed system. Values were
    /// resolved and copied into `bootstrap_values` before any machine job
    /// started; only their bytes travel over SSH stdin.
    async fn install_bootstrap_secrets(
        &self,
        name: &str,
        target: &SshTarget,
        ssh_opts: &[String],
        secrets: &[BootstrapSecret],
        bootstrap_values: &BootstrapValues,
    ) -> Result<()> {
        for secret in secrets {
            let contents = bootstrap_values.get(&secret.secret).ok_or_else(|| {
                miette!(
                    "SecretSpec secret {:?} for machines.{name} was not resolved",
                    secret.secret
                )
            })?;

            let mnt_path = format!("/mnt{}", secret.target);
            self.stream_install_file(
                target,
                ssh_opts,
                "/mnt",
                &mnt_path,
                &secret.mode,
                &secret.owner,
                contents.expose_secret(),
                &format!(
                    "SecretSpec secret {:?} at {} on machines.{name}",
                    secret.secret, secret.target
                ),
            )
            .await?;
        }

        Ok(())
    }

    /// Stream exact bytes over SSH stdin and atomically install them with the
    /// requested metadata. No payload is placed in argv or the remote script.
    #[allow(clippy::too_many_arguments)]
    async fn stream_install_file(
        &self,
        target: &SshTarget,
        ssh_opts: &[String],
        allowed_root: &str,
        destination: &str,
        mode: &str,
        owner: &str,
        contents: &[u8],
        description: &str,
    ) -> Result<()> {
        let script = install_file_receiver_script(allowed_root, destination, mode, owner);
        let mut cmd = process::Command::new("ssh");
        for opt in ssh_opts_argv(ssh_opts) {
            cmd.arg(opt);
        }
        if let Some(port) = target.port() {
            cmd.arg("-p").arg(port.to_string());
        }
        cmd.arg(target.ssh_destination()).arg(&script);
        clear_target_secretspec_local_env(&mut cmd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        cmd.kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .into_diagnostic()
            .wrap_err_with(|| format!("Failed to start SSH while installing {description}"))?;
        let write_result = async {
            use tokio::io::AsyncWriteExt;
            let mut stdin = child.stdin.take().ok_or_else(|| {
                miette!("SSH stdin was not available while installing {description}")
            })?;
            let header = format!("{}\n", contents.len());
            stdin.write_all(header.as_bytes()).await.into_diagnostic()?;
            stdin.write_all(contents).await.into_diagnostic()?;
            stdin.shutdown().await.into_diagnostic()?;
            Ok::<(), miette::Report>(())
        }
        .await;
        if let Err(error) = write_result {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(error).wrap_err_with(|| format!("Failed to stream {description}"));
        }
        let status = child.wait().await.into_diagnostic()?;
        if !status.success() {
            bail!("Failed to install {description}");
        }
        Ok(())
    }

    /// Resolve bootstrap values on the installer itself. The workstation sends
    /// only the self-contained SecretSpec manifest; provider authentication and secret
    /// bytes remain on the target. The resolver is part of the just-installed
    /// NixOS toplevel and therefore already present in the copied closure.
    async fn install_target_bootstrap_secrets(
        &self,
        name: &str,
        target: &SshTarget,
        ssh_opts: &[String],
        install: TargetBootstrapInstall<'_>,
    ) -> Result<()> {
        let secretspec_bin = install
            .toplevel
            .join("sw/bin")
            .join(TARGET_SECRETSPEC_LAUNCHER);
        let script = target_secretspec_installer_script(
            "/mnt",
            &secretspec_bin,
            name,
            install.settings.profile.as_deref(),
            install.settings.provider.as_deref(),
            install.secrets,
        );

        let mut cmd = process::Command::new("ssh");
        for opt in ssh_opts_argv(ssh_opts) {
            cmd.arg(opt);
        }
        if let Some(port) = target.port() {
            cmd.arg("-p").arg(port.to_string());
        }
        cmd.arg(target.ssh_destination()).arg(&script);
        clear_target_secretspec_local_env(&mut cmd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        cmd.kill_on_drop(true);

        let mut child = cmd.spawn().into_diagnostic().wrap_err_with(|| {
            format!("Failed to start target-side SecretSpec for machines.{name}")
        })?;
        let manifest = install.manifest.expose_secret();
        let write_result = async {
            use tokio::io::AsyncWriteExt;
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| miette!("SSH stdin was not available for machines.{name}"))?;
            let header = format!("{}\n", manifest.len());
            stdin.write_all(header.as_bytes()).await.into_diagnostic()?;
            stdin.write_all(manifest).await.into_diagnostic()?;
            stdin.shutdown().await.into_diagnostic()?;
            Ok::<(), miette::Report>(())
        }
        .await;
        if let Err(error) = write_result {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(error).wrap_err_with(|| {
                format!("Failed to send SecretSpec manifest to machines.{name}")
            });
        }

        let status = child.wait().await.into_diagnostic()?;
        if !status.success() {
            bail!("Target-side SecretSpec bootstrap failed for machines.{name}");
        }
        Ok(())
    }

    /// Keep the post-kexec SSH identity across first boot by copying host keys
    /// from the installer's `/etc/ssh/` into `/mnt/etc/ssh/`.
    async fn install_copy_host_keys(&self, target: &SshTarget, ssh_opts: &[String]) -> Result<()> {
        self.ssh_run(
            target,
            ssh_opts,
            "mkdir -p /mnt/etc/ssh && cp /etc/ssh/ssh_host_* /mnt/etc/ssh/",
        )
        .await
        .wrap_err("Failed to copy SSH host keys to installed system")?;
        Ok(())
    }

    /// Phase 5: reboot into the installed system.
    async fn install_reboot(&self, target: &SshTarget, ssh_opts: &[String]) -> Result<()> {
        let previous_boot_id = self.ssh_read_boot_id(target, ssh_opts).await.wrap_err(
            "Cannot reach target to reboot — SSH connection failed before issuing reboot",
        )?;
        let status = self.ssh_status(target, ssh_opts, "reboot").await?;
        match classify_reboot_ssh_status(&status) {
            RebootSshOutcome::Accepted => return Ok(()),
            RebootSshOutcome::Rejected => {
                bail!(
                    "ssh {} 'reboot' exited with {status}; the target did not accept the reboot command",
                    target.ssh_destination()
                );
            }
            RebootSshOutcome::VerifyTransition => {}
        }

        // OpenSSH uses 255 both for an expected connection drop during reboot
        // and for transport failures. Accept it only if the old boot actually
        // disappears or a different boot ID becomes visible.
        self.ssh_wait_for_boot_change(target, ssh_opts, &previous_boot_id, 30, true)
            .await
            .wrap_err(
                "SSH disconnected while issuing reboot, but the target stayed on the old boot",
            )
    }

    /// The SSH invocation shared by every captured executor round trip.
    ///
    /// `kill_on_drop` terminates `ssh` itself when the future is abandoned, so
    /// an attempt that outlives its observation window leaves nothing behind.
    fn ssh_capture_command(
        target: &SshTarget,
        user_ssh_opts: &[String],
        script: &str,
    ) -> process::Command {
        let mut cmd = process::Command::new("ssh");
        for opt in ssh_opts_argv(user_ssh_opts) {
            cmd.arg(opt);
        }
        if let Some(port) = target.port() {
            cmd.arg("-p").arg(port.to_string());
        }
        cmd.arg(target.ssh_destination()).arg(script);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        cmd
    }

    /// Like `ssh_run` but captures stdout into a String.
    async fn ssh_run_capture(
        &self,
        target: &SshTarget,
        user_ssh_opts: &[String],
        script: &str,
    ) -> Result<String> {
        let output = Self::ssh_capture_command(target, user_ssh_opts, script)
            .output()
            .await
            .into_diagnostic()
            .wrap_err("Failed to spawn ssh")?;
        if !output.status.success() {
            bail!(
                "ssh {} '{}' exited with {}",
                target.ssh_destination(),
                script,
                output.status
            );
        }
        String::from_utf8(output.stdout)
            .into_diagnostic()
            .wrap_err("ssh stdout was not valid UTF-8")
    }

    async fn ssh_read_boot_id(
        &self,
        target: &SshTarget,
        user_ssh_opts: &[String],
    ) -> Result<String> {
        let output = self
            .ssh_run_capture(target, user_ssh_opts, "cat /proc/sys/kernel/random/boot_id")
            .await?;
        let boot_id = output.trim();
        if boot_id.is_empty() {
            bail!(
                "SSH to {} returned an empty kernel boot ID",
                target.ssh_destination()
            );
        }
        Ok(boot_id.to_string())
    }

    /// Probe the kernel boot ID without surfacing transient SSH errors. This is
    /// used only inside bounded transition polling loops.
    async fn ssh_probe_boot_id(
        &self,
        target: &SshTarget,
        user_ssh_opts: &[String],
    ) -> Option<String> {
        let mut probe_opts = vec!["-o".to_string(), "ConnectTimeout=5".to_string()];
        probe_opts.extend(user_ssh_opts.iter().cloned());
        let mut cmd = process::Command::new("ssh");
        for opt in ssh_opts_argv(&probe_opts) {
            cmd.arg(opt);
        }
        if let Some(port) = target.port() {
            cmd.arg("-p").arg(port.to_string());
        }
        cmd.arg(target.ssh_destination())
            .arg("cat /proc/sys/kernel/random/boot_id");
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let output = cmd.output().await.ok()?;
        if !output.status.success() {
            return None;
        }
        let output = String::from_utf8(output.stdout).ok()?;
        let boot_id = output.trim();
        (!boot_id.is_empty()).then(|| boot_id.to_string())
    }

    /// Wait until the target is no longer the kernel boot observed before a
    /// kexec or reboot command. Kexec requires the replacement boot to be SSH
    /// ready; reboot may accept the expected interval where SSH is unreachable.
    async fn ssh_wait_for_boot_change(
        &self,
        target: &SshTarget,
        user_ssh_opts: &[String],
        previous_boot_id: &str,
        timeout_secs: u64,
        accept_unreachable: bool,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        let probe_interval = std::time::Duration::from_secs(5);
        loop {
            let observed_boot_id = self.ssh_probe_boot_id(target, user_ssh_opts).await;
            if boot_change_observed(
                previous_boot_id,
                observed_boot_id.as_deref(),
                accept_unreachable,
            ) {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "SSH to {} remained on kernel boot {previous_boot_id} for {timeout_secs}s",
                    target.ssh_destination(),
                );
            }
            tokio::time::sleep(probe_interval).await;
        }
    }

    pub async fn machines_deploy(
        &self,
        names: &[String],
        max_concurrent: Option<usize>,
        use_machines_as_builders: bool,
        yes: bool,
    ) -> Result<()> {
        validate_unique_machine_names(names, "deploy")?;
        let meta = self.load_machines_meta().await?;
        let selected: Vec<String> = if names.is_empty() {
            meta.iter()
                .filter(|(_, machine)| machine.target.host.is_some())
                .map(|(name, _)| name.clone())
                .collect()
        } else {
            names.to_vec()
        };
        for name in &selected {
            if !meta.contains_key(name) {
                bail!(
                    "Unknown machine: {name}. Available: {}",
                    meta.keys().cloned().collect::<Vec<_>>().join(", ")
                );
            }
        }
        if selected.is_empty() {
            return Ok(());
        }
        if max_concurrent == Some(0) {
            bail!("--max-concurrent must be greater than zero");
        }
        if use_machines_as_builders {
            configure_remote_builders(self, &meta, &HashSet::new())?;
        }
        let json = self.machines_plan(&selected).await?;
        let plan = MachinePlan::parse(&json)?;
        Self::validate_plan_impact(&plan)?;
        let id = self.save_machine_plan(&json, &plan).await?;
        eprintln!("{}\nSaved plan: {id}", plan.summary());
        if !yes {
            if !crate::terminal::can_use_stdin_interactively() {
                bail!(
                    "Deployment needs confirmation. Run interactively, pass --yes, or review and apply saved plan {id}"
                );
            }
            if !dialoguer::Confirm::new()
                .with_prompt("Apply this fleet plan?")
                .default(false)
                .interact()
                .into_diagnostic()?
            {
                eprintln!("Deployment cancelled. Saved plan: {id}");
                return Ok(());
            }
        }
        // Apply the in-memory artifact that was displayed, not a reread of a
        // file that could have changed while the user was reviewing it.
        self.apply_machine_plan(plan, max_concurrent).await
    }

    /// Load the metadata attrset for every machine defined in `devenv.nix`.
    ///
    /// Goes through the `machinesMeta` option specifically (not `machines`)
    /// so that `devenv eval` does not try to serialise user-supplied NixOS
    /// module functions or force `build.*` closures for unrelated machines.
    async fn load_machine_install_check(&self, name: &str) -> Result<MachineInstallCheck> {
        let attr = format!("devenv.config.machines.{name}.installCheck");
        let json = self.backend.eval_devenv(&[attr.as_str()]).await?;
        serde_json::from_str(&json)
            .into_diagnostic()
            .wrap_err_with(|| format!("Failed to parse installCheck JSON for machines.{name}"))
    }

    async fn load_machines_meta(&self) -> Result<BTreeMap<String, MachineMeta>> {
        let json = self
            .backend
            .eval_devenv(&["devenv.config.machinesMeta"])
            .await
            .wrap_err("Failed to load machinesMeta from devenv.nix")?;
        let meta: BTreeMap<String, MachineMeta> = serde_json::from_str(&json)
            .into_diagnostic()
            .wrap_err("Failed to parse machinesMeta JSON")?;
        for name in meta.keys() {
            validate_machine_name(name)
                .wrap_err("Rejecting machine with an unsafe attribute name")?;
        }
        Ok(meta)
    }

    /// Build every selected role and review the exact outputs applied later.
    pub async fn machines_plan(&self, names: &[String]) -> Result<String> {
        validate_unique_machine_names(names, "plan")?;
        let meta = self.load_machines_meta().await?;
        let selected: Vec<&str> = if names.is_empty() {
            meta.iter()
                .filter(|(_, m)| m.target.host.is_some())
                .map(|(n, _)| n.as_str())
                .collect()
        } else {
            names.iter().map(String::as_str).collect()
        };
        // Validate the entire selection before any builds or remote queries.
        for name in &selected {
            let machine = meta
                .get(*name)
                .ok_or_else(|| miette!("Unknown machine: {name}"))?;
            machine.deployment_image(name)?;
            if !machine.has_nixos && !machine.has_nix_darwin && !machine.has_home_manager {
                bail!(
                    "machines.{name} has no deployable role set (nixos, nix-darwin, or home-manager)"
                );
            }
            if machine.has_nixos && machine.has_nix_darwin {
                bail!("machines.{name} cannot deploy both NixOS and nix-darwin");
            }
            if (machine.has_nixos || machine.has_nix_darwin) && machine.target.host.is_none() {
                let role = if machine.has_nixos {
                    "nixos"
                } else {
                    "nix-darwin"
                };
                bail!("machines.{name}.{role} requires target.host for system deployment");
            }
            if let Some(host) = &machine.target.host {
                SshTarget::parse(host)?;
            }
        }
        let mut machines = BTreeMap::new();
        for name in selected {
            let machine = &meta[name];
            let nixos = if machine.has_nixos {
                Some(self.plan_nixos(name, machine).await?)
            } else {
                None
            };
            let nix_darwin = if machine.has_nix_darwin {
                Some(
                    self.build_machine_role(name, "nix-darwin")
                        .await?
                        .display()
                        .to_string(),
                )
            } else {
                None
            };
            let home_manager = if machine.has_home_manager {
                Some(
                    self.build_machine_role(name, "home-manager")
                        .await?
                        .display()
                        .to_string(),
                )
            } else {
                None
            };
            machines.insert(
                name.to_owned(),
                MachinePlanEntry {
                    image: machine.deployment_image(name)?,
                    target: machine.target.host.clone(),
                    ssh_opts: machine.target.ssh_opts.clone(),
                    system: machine.deployment_system(name)?.to_owned(),
                    nixos,
                    nix_darwin,
                    home_manager,
                },
            );
        }
        Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&MachinePlan {
                version: 5,
                scope: "fleet".into(),
                machines,
            })
            .into_diagnostic()?
        ))
    }

    async fn plan_nixos(&self, name: &str, machine: &MachineMeta) -> Result<NixosPlan> {
        let target = SshTarget::parse(machine.target.host.as_deref().unwrap())?;
        let requested = self.build_machine_role(name, "nixos").await?;
        let executor = self.build_machine_role(name, "deployer").await?;
        let closure = process::Command::new("nix-store")
            .args(["--query", "--requisites"])
            .arg(&requested)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .output()
            .await
            .into_diagnostic()
            .wrap_err("Failed to query the requested system closure")?;
        if !closure.status.success() {
            bail!("Requested system closure query failed: {}", closure.status);
        }
        let closure = String::from_utf8(closure.stdout).into_diagnostic()?;
        let mut requested_closure = BTreeSet::new();
        for path in closure.lines() {
            validate_plan_store_path(path)?;
            requested_closure.insert(path.to_owned());
        }
        if !requested_closure.contains(requested.to_string_lossy().as_ref()) {
            bail!("Requested system closure is incomplete");
        }
        let output = self.executor_ssh_capture(&target, &machine.target.ssh_opts, MACHINE_PLAN_OBSERVATION)
                .await.wrap_err_with(|| format!("Could not observe {name} for deployment preview; the target may have changed during observation"))?;
        let (running, profile, current_closure) = parse_plan_observation(&output)?;
        let requested_facts = Facts::parse(
            &std::fs::read_to_string(requested.join(MACHINE_FACTS_PATH))
                .into_diagnostic()
                .wrap_err(
                    "Requested system has no readable access facts; rebuild with current devenv",
                )?,
        )?;
        let (observed, current_facts) = self
            .observe_machine_facts(&target, &machine.target.ssh_opts)
            .await?;
        if observed != running {
            bail!("Target generation changed while planning {name}");
        }
        let findings = impact::analyze(current_facts.as_ref(), &requested_facts);
        let added: Vec<_> = requested_closure.difference(&current_closure).collect();
        let removed: Vec<_> = current_closure.difference(&requested_closure).collect();
        Ok(NixosPlan {
            current_facts,
            requested_facts,
            findings,
            executor: executor.display().to_string(),
            system_changed: Path::new(&running) != requested,
            profile_changed: Path::new(&profile) != requested,
            current_system: running,
            current_profile: profile,
            requested_system: requested.display().to_string(),
            added_store_paths: added.into_iter().cloned().collect(),
            removed_store_paths: removed.into_iter().cloned().collect(),
        })
    }

    async fn observe_machine_facts(
        &self,
        target: &SshTarget,
        ssh_opts: &[String],
    ) -> Result<(String, Option<Facts>)> {
        let output = self
            .executor_ssh_capture(target, ssh_opts, MACHINE_FACTS_OBSERVATION)
            .await?;
        let (running, contents) = output
            .split_once('\n')
            .ok_or_else(|| miette!("Invalid target facts response"))?;
        validate_plan_store_path(running)?;
        let facts = if contents.trim() == "null" {
            None
        } else {
            Some(Facts::parse(contents)?)
        };
        Ok((running.to_owned(), facts))
    }

    fn validate_plan_impact(plan: &MachinePlan) -> Result<()> {
        let errors: Vec<_> = plan
            .machines
            .iter()
            .filter_map(|(name, e)| {
                let nixos = e.nixos.as_ref()?;
                impact::has_errors(&nixos.findings)
                    .then(|| format!("{name}:\n{}", impact::summary(&nixos.findings)))
            })
            .collect();
        if !errors.is_empty() {
            bail!("Access checks block deployment:\n{}", errors.join("\n"));
        }
        Ok(())
    }

    async fn preflight_machine_plan(&self, plan: &MachinePlan) -> Result<()> {
        for (name, entry) in &plan.machines {
            let Some(host) = &entry.target else { continue };
            let target = SshTarget::parse(host)?;
            if let Some(nixos) = &entry.nixos {
                let output = self
                    .executor_ssh_capture(&target, &entry.ssh_opts, MACHINE_PLAN_OBSERVATION)
                    .await?;
                let (running, profile, _) = parse_plan_observation(&output)?;
                if running != nixos.current_system || profile != nixos.current_profile {
                    bail!(
                        "Stale deployment plan for {name}: target generations changed; create a new plan"
                    );
                }
                let (observed, facts) =
                    self.observe_machine_facts(&target, &entry.ssh_opts).await?;
                if observed != running || facts != nixos.current_facts {
                    bail!(
                        "Stale deployment plan for {name}: target access facts changed; create a new plan"
                    );
                }
            } else {
                // Direct roles have no transactional generation checkpoint.
                // Still require every target to be reachable before activation.
                self.executor_ssh_capture(
                    &target,
                    &entry.ssh_opts,
                    "true # devenv-machine-preflight",
                )
                .await
                .wrap_err_with(|| format!("Could not reach {name} during fleet preparation"))?;
            }
        }
        Ok(())
    }

    /// Evaluation and read-only SSH only. Returns output plus whether policy failed.
    pub async fn machines_check(&self, names: &[String], json: bool) -> Result<(String, bool)> {
        validate_unique_machine_names(names, "check")?;
        let meta = self.load_machines_meta().await?;
        let selected: Vec<_> = if names.is_empty() {
            meta.iter()
                .filter(|(_, m)| m.has_nixos && m.target.host.is_some())
                .map(|(n, _)| n.clone())
                .collect()
        } else {
            names.to_vec()
        };
        // Validate all names before any remote observations.
        for name in &selected {
            let machine = meta
                .get(name)
                .ok_or_else(|| miette!("Unknown machine: {name}"))?;
            machine.deployment_image(name)?;
            if !machine.has_nixos {
                bail!("Access checks require a NixOS role on machines.{name}");
            }
            SshTarget::parse(
                machine
                    .target
                    .host
                    .as_deref()
                    .ok_or_else(|| miette!("machines.{name} requires target.host"))?,
            )?;
        }
        let mut reports = BTreeMap::new();
        let mut text = String::from(
            "Configuration access check only. No builds, closure comparison, or activation health checks.\n",
        );
        let mut failed = false;
        for name in selected {
            let machine = &meta[&name];
            let attr = format!("devenv.config.machines.{name}.deploy.facts");
            let requested = Facts::parse(&self.backend.eval_devenv(&[&attr]).await?)?;
            let target = SshTarget::parse(machine.target.host.as_deref().unwrap())?;
            let (running, current) = self
                .observe_machine_facts(&target, &machine.target.ssh_opts)
                .await?;
            let findings = impact::analyze(current.as_ref(), &requested);
            failed |= impact::has_errors(&findings);
            text.push_str(&format!("\n{name}:\n{}", impact::summary(&findings)));
            if findings.is_empty() {
                text.push_str("  No declared access risks found. Reachability is not proven.\n");
            }
            reports.insert(
                name,
                serde_json::json!({"currentSystem": running, "currentFacts": current,
                "requestedFacts": requested, "findings": findings}),
            );
        }
        let output =
            if json {
                format!("{}\n", serde_json::to_string_pretty(&serde_json::json!({
            "version": 1, "scope": "configuration-access", "buildsPerformed": false,
            "closureCompared": false, "activationHealthChecked": false, "machines": reports
        })).into_diagnostic()?)
            } else {
                text
            };
        Ok((output, failed))
    }

    /// Apply pinned outputs without evaluating or rebuilding machine roles.
    pub async fn machines_apply(&self, path: &Path, max_concurrent: Option<usize>) -> Result<()> {
        let path = if let Some(id) = path.to_str().filter(|id| {
            id.starts_with("plan-") && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        }) {
            self.dotfile()
                .join("machine-plans")
                .join(id)
                .join("plan.json")
        } else {
            path.to_path_buf()
        };
        let plan = MachinePlan::parse(
            &std::fs::read_to_string(&path)
                .into_diagnostic()
                .wrap_err_with(|| format!("Could not read deployment plan {}", path.display()))?,
        )?;
        self.apply_machine_plan(plan, max_concurrent).await
    }

    pub async fn machines_saved_plan(&self, names: &[String], json: bool) -> Result<String> {
        let contents = self.machines_plan(names).await?;
        let plan = MachinePlan::parse(&contents)?;
        let id = self.save_machine_plan(&contents, &plan).await?;
        if json {
            return Ok(contents);
        }
        Ok(format!(
            "{}\nSaved plan: {id}\nApply with: devenv machines apply {id}\n",
            plan.summary()
        ))
    }

    async fn save_machine_plan(&self, contents: &str, plan: &MachinePlan) -> Result<String> {
        use std::io::Write;
        let directory = self.dotfile().join("machine-plans");
        std::fs::create_dir_all(&directory).into_diagnostic()?;
        let saved = tempfile::Builder::new()
            .prefix("plan-")
            .rand_bytes(24)
            .tempdir_in(&directory)
            .into_diagnostic()?;
        let mut file = std::fs::File::create(saved.path().join("plan.json")).into_diagnostic()?;
        file.write_all(contents.as_bytes()).into_diagnostic()?;
        file.sync_all().into_diagnostic()?;
        for (name, entry) in &plan.machines {
            for (role, package, _) in entry.outputs() {
                self.backend()
                    .store()
                    .add_gc_root(
                        &saved.path().join(format!("{name}-{role}")),
                        &devenv_core::store::StorePath::from(Path::new(package)),
                    )
                    .await?;
            }
        }
        let path = saved.keep();
        Ok(path.file_name().unwrap().to_string_lossy().into_owned())
    }

    async fn apply_machine_plan(
        &self,
        plan: MachinePlan,
        max_concurrent: Option<usize>,
    ) -> Result<()> {
        if max_concurrent == Some(0) {
            bail!("--max-concurrent must be greater than zero");
        }
        Self::validate_plan_impact(&plan)?;
        let meta = self.load_machines_meta().await?;
        for (name, entry) in &plan.machines {
            let machine = meta
                .get(name)
                .ok_or_else(|| miette!("Unknown machine in plan: {name}"))?;
            if machine.has_nixos != entry.nixos.is_some()
                || machine.has_nix_darwin != entry.nix_darwin.is_some()
                || machine.has_home_manager != entry.home_manager.is_some()
                || machine.deployment_image(name)? != entry.image
                || machine.deployment_system(name)? != entry.system
                || machine.target.host != entry.target
                || machine.target.ssh_opts != entry.ssh_opts
            {
                bail!(
                    "Machine {name} no longer matches the planned roles, target, SSH options, system, or image; create a new plan"
                );
            }
            if let Some(nixos) = &entry.nixos {
                let pinned_facts = Facts::parse(
                    &std::fs::read_to_string(
                        Path::new(&nixos.requested_system).join(MACHINE_FACTS_PATH),
                    )
                    .into_diagnostic()?,
                )?;
                if pinned_facts != nixos.requested_facts {
                    bail!("Planned access facts do not match the pinned system for {name}");
                }
            }
            for (_, package, binary) in entry.outputs() {
                if !Path::new(package).join(binary).is_file() {
                    bail!(
                        "Planned output {package} is unavailable or incomplete; create a new plan"
                    );
                }
            }
        }
        self.preflight_machine_plan(&plan).await?;
        for entry in plan.machines.values() {
            if let Some(host) = &entry.target {
                let target = SshTarget::parse(host)?;
                for (_, path, _) in entry.outputs() {
                    self.nix_copy(&target, Path::new(path), &entry.ssh_opts)
                        .await?;
                }
            }
        }
        self.preflight_machine_plan(&plan).await?;
        // Bound concurrency in batches. On failure, finish every in-flight
        // machine and stop before starting the next batch, never canceling a
        // running activation merely because a different machine failed.
        let entries: Vec<_> = plan.machines.iter().collect();
        let mut completed = Vec::new();
        for batch in entries.chunks(max_concurrent.unwrap_or(1)) {
            let results = futures::future::join_all(batch.iter().map(|(name, entry)| async move {
                let activity = activity!(INFO, operation, format!("Deploying {name}"));
                let result = self
                    .activate_machine_plan(name, entry)
                    .in_activity(&activity)
                    .await;
                if result.is_err() {
                    activity.fail();
                }
                (*name, result)
            }))
            .await;
            let mut failures = Vec::new();
            for (name, result) in results {
                match result {
                    Ok(()) => {
                        eprintln!("{name}: deployed");
                        completed.push(name.as_str());
                    }
                    Err(error) => failures.push(format!("{name}: {error}")),
                }
            }
            if !failures.is_empty() {
                bail!(
                    "Fleet deployment stopped. Completed: {}. No further machines were started.\n{}",
                    if completed.is_empty() {
                        "none".into()
                    } else {
                        completed.join(", ")
                    },
                    failures.join("\n")
                );
            }
        }
        Ok(())
    }

    async fn activate_machine_plan(&self, name: &str, entry: &MachinePlanEntry) -> Result<()> {
        let target = entry.target.as_deref().map(SshTarget::parse).transpose()?;
        if let Some(nixos) = &entry.nixos {
            self.run_machine_transaction(
                name,
                target.as_ref().unwrap(),
                &entry.ssh_opts,
                &Path::new(&nixos.executor).join("bin/devenv-machine-deploy"),
                Some(Path::new(&nixos.requested_system)),
                Some((&nixos.current_system, &nixos.current_profile)),
            )
            .await?;
        }
        if let Some(path) = &entry.nix_darwin {
            self.ssh_run(target.as_ref().unwrap(), &entry.ssh_opts, &nix_darwin_activation_script(Path::new(path))).await
                .wrap_err_with(|| format!("nix-darwin activation failed on {name}; direct activation may have partially applied"))?;
        }
        if let Some(path) = &entry.home_manager {
            let activate = Path::new(path).join("activate");
            let result = if let Some(target) = &target {
                self.ssh_run(
                    target,
                    &entry.ssh_opts,
                    &shell_quote(&activate.display().to_string()),
                )
                .await
            } else {
                let status = process::Command::new(&activate)
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .status()
                    .await
                    .into_diagnostic()?;
                if status.success() {
                    Ok(())
                } else {
                    Err(miette!("home-manager activation exited with {status}"))
                }
            };
            result.wrap_err_with(|| format!("home-manager activation failed on {name}; any completed system activation remains applied"))?;
        }
        Ok(())
    }

    /// Read durable target state without forcing any machine build outputs.
    pub async fn machines_status(&self, names: &[String]) -> Result<String> {
        let meta = self.load_machines_meta().await?;
        let selected: Vec<&str> = if names.is_empty() {
            meta.iter()
                .filter(|(_, m)| m.has_nixos && m.target.host.is_some())
                .map(|(name, _)| name.as_str())
                .collect()
        } else {
            names.iter().map(String::as_str).collect()
        };
        let mut result = BTreeMap::new();
        for name in selected {
            let machine = meta
                .get(name)
                .ok_or_else(|| miette!("Unknown machine: {name}"))?;
            let host = machine.target.host.as_deref().ok_or_else(|| {
                miette!("machines.{name} requires target.host for deployment status")
            })?;
            if !machine.has_nixos {
                bail!("Deployment status requires a NixOS role on machines.{name}");
            }
            let target = SshTarget::parse(host)?;
            let script = format!(
                "test \"$(id -u)\" = 0 || {{ echo 'Deployment status requires root SSH' >&2; exit 1; }}; \
                 if test -x {MACHINE_EXECUTOR}; then {MACHINE_EXECUTOR} status; \
                 elif test -e /var/lib/devenv-machines/current.json; then \
                 echo 'Recorded deployment executor is unavailable' >&2; exit 1; \
                 else printf '%s\\n' '{{\"version\":1,\"phase\":\"uninitialized\"}}'; fi"
            );
            let output = self
                .executor_ssh_capture(&target, &machine.target.ssh_opts, &script)
                .await?;
            result.insert(
                name,
                serde_json::from_str::<serde_json::Value>(&output).into_diagnostic()?,
            );
        }
        Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&result).into_diagnostic()?
        ))
    }

    pub async fn machines_rollback(&self, name: &str) -> Result<()> {
        let meta = self.load_machines_meta().await?;
        let machine = meta
            .get(name)
            .ok_or_else(|| miette!("Unknown machine: {name}"))?;
        if !machine.has_nixos {
            bail!("Rollback requires a NixOS role on machines.{name}");
        }
        let host = machine
            .target
            .host
            .as_deref()
            .ok_or_else(|| miette!("machines.{name} requires target.host for rollback"))?;
        self.run_machine_transaction(
            name,
            &SshTarget::parse(host)?,
            &machine.target.ssh_opts,
            Path::new(MACHINE_EXECUTOR),
            None,
            None,
        )
        .await
    }

    async fn run_machine_transaction(
        &self,
        name: &str,
        target: &SshTarget,
        ssh_opts: &[String],
        executable: &Path,
        toplevel: Option<&Path>,
        expected: Option<(&str, &str)>,
    ) -> Result<()> {
        // Generate the ID locally so a lost submission response still has a
        // known identity. The temporary file carries no deployment contents.
        let request = tempfile::Builder::new()
            .prefix("deployment-")
            .rand_bytes(24)
            .tempfile()
            .into_diagnostic()?;
        let id = request
            .path()
            .file_name()
            .ok_or_else(|| miette!("Could not allocate a deployment ID"))?
            .to_string_lossy();
        let executable = shell_quote(&executable.display().to_string());
        let mut command = match toplevel {
            Some(path) => format!(
                "{executable} start {} {}",
                shell_quote(&id),
                shell_quote(&path.display().to_string())
            ),
            None => format!("{executable} rollback {}", shell_quote(&id)),
        };
        if let Some((running, profile)) = expected {
            command.push_str(&format!(
                " --expected-system {} --expected-profile {}",
                shell_quote(running),
                shell_quote(profile)
            ));
        }
        let activity = activity!(INFO, operation, format!("NixOS transaction {id}"));
        async {
            self.executor_ssh_capture(target, ssh_opts, &command)
                .await
                .wrap_err_with(|| format!(
                    "Could not acknowledge transaction {id} on {name}. It may have started; \
                     inspect `devenv machines status {name}` before retrying."
                ))?;

            let deadline = tokio::time::Instant::now() + TRANSACTION_OBSERVATION_DEADLINE;
            // The target only answers about this transaction while it can see
            // the activation unit. A start, switch, health check, or reboot can
            // make that answer unavailable, and a status round trip can fail
            // while the target is busy; neither is a decision. Keep watching the
            // same ID, and stop guessing once a gap this long passes without a
            // positive observation.
            let mut last_positive = tokio::time::Instant::now();
            let mut gap_reason = String::from("no status was observed");
            let mut confirmation_requested = false;
            loop {
                // Nothing is issued or acted on outside the window that remains
                // for watching this transaction.
                if let Some(report) = transaction_observation_expired(
                    id.as_ref(),
                    name,
                    deadline,
                    last_positive,
                    &gap_reason,
                ) {
                    return Err(report);
                }
                let limit = MACHINE_SSH_TIMEOUT
                    .min(transaction_observation_window(last_positive, deadline));
                let observation = self
                    .observe_transaction(target, ssh_opts, name, &executable, id.as_ref(), limit)
                    .await?;
                // An answer that arrives after the window closed is history, not
                // a decision: check before confirming or reporting success.
                if let TransactionObservation::Unreachable(error) = &observation {
                    gap_reason = format!("the target could not be observed ({error})");
                }
                if let Some(report) = transaction_observation_expired(
                    id.as_ref(),
                    name,
                    deadline,
                    last_positive,
                    &gap_reason,
                ) {
                    return Err(report);
                }
                match observation {
                    TransactionObservation::Decision(decision) => match decision {
                        TransactionDecision::Succeeded => return Ok(()),
                        TransactionDecision::RolledBack(error) => bail!(
                            "Transaction {id} was rolled back on {name}: {error}"
                        ),
                        TransactionDecision::RollbackFailed(error) => bail!(
                            "Transaction {id} failed and automatic rollback failed on {name}: {error}. Inspect `devenv machines status {name}` before recovery."
                        ),
                        TransactionDecision::Failed(error) => bail!(
                            "Transaction {id} failed on {name}: {error}. Inspect \
                             `devenv machines status {name}` before deciding whether to roll back or create a new plan."
                        ),
                        TransactionDecision::AwaitingConfirmation => {
                            last_positive = tokio::time::Instant::now();
                            if confirmation_requested {
                                // Confirming is a write. A target that still
                                // reports the transaction as awaiting
                                // confirmation after one was sent is read back
                                // instead: a second write can collide with the
                                // handler that holds the executor's lock and
                                // report a fault for a deployment that
                                // succeeded.
                                gap_reason = format!(
                                    "confirmation of {id} has no acknowledged result"
                                );
                            } else {
                                confirmation_requested = true;
                                // A fresh SSH round trip after target-side health
                                // checks confirms that the controller can reach
                                // this generation. The reply is the executor's
                                // own record, so it ends observation when it
                                // proves success.
                                let limit = MACHINE_SSH_TIMEOUT.min(
                                    transaction_observation_window(last_positive, deadline),
                                );
                                let confirmed = self
                                    .confirm_transaction(
                                        target,
                                        ssh_opts,
                                        name,
                                        &executable,
                                        id.as_ref(),
                                        limit,
                                    )
                                    .await
                                    .wrap_err_with(|| format!(
                                        "Could not acknowledge confirmation of {id}; inspect `devenv machines status {name}`"
                                    ))?;
                                // A reply that arrives after the window closed
                                // is history, not a decision.
                                if let Some(report) = transaction_observation_expired(
                                    id.as_ref(),
                                    name,
                                    deadline,
                                    last_positive,
                                    &gap_reason,
                                ) {
                                    return Err(report);
                                }
                                if confirmed {
                                    return Ok(());
                                }
                                gap_reason = format!(
                                    "confirmation of {id} has no acknowledged result"
                                );
                            }
                        }
                        TransactionDecision::Pending => {
                            last_positive = tokio::time::Instant::now();
                        }
                        TransactionDecision::Unknown(detail) => {
                            gap_reason = match detail {
                                Some(detail) => format!(
                                    "the target reports the transaction without its progress ({detail})"
                                ),
                                None => String::from(
                                    "the target reports the transaction without its progress",
                                ),
                            };
                        }
                    },
                    // Recorded above, where the window check needs it.
                    TransactionObservation::Unreachable(_) => {}
                }
                let pause = TRANSACTION_OBSERVATION_INTERVAL
                    .min(transaction_observation_window(last_positive, deadline));
                if pause.is_zero() {
                    continue;
                }
                tokio::time::sleep(pause).await;
            }
        }
        .in_activity(&activity)
        .await
    }

    /// Run one captured executor request, bounded by the time it may take.
    ///
    /// `None` means the round trip produced no answer before its bound elapsed.
    async fn executor_round_trip(
        &self,
        target: &SshTarget,
        ssh_opts: &[String],
        script: &str,
        limit: std::time::Duration,
    ) -> Result<Option<std::process::Output>> {
        let mut round_trip = Self::ssh_capture_command(target, ssh_opts, script);
        match tokio::time::timeout(limit, round_trip.output()).await {
            Err(_) => Ok(None),
            Ok(Err(error)) => Err(error).into_diagnostic().wrap_err("Failed to spawn ssh"),
            Ok(Ok(output)) => Ok(Some(output)),
        }
    }

    /// Read the target's view of the transaction without changing it.
    ///
    /// A document that answers for this ID is classified, and one that does not
    /// is a contract violation. A round trip that times out, or that OpenSSH
    /// reports as 255 for a dropped connection, is a gap in observation; any
    /// other failure is a fault on the target and is reported at once. The
    /// caller names the shell-quoted executor, and this asks only for its
    /// `status`, bounded by the time this one answer may take.
    async fn observe_transaction(
        &self,
        target: &SshTarget,
        ssh_opts: &[String],
        name: &str,
        executable: &str,
        id: &str,
        limit: std::time::Duration,
    ) -> Result<TransactionObservation> {
        let script = format!("{executable} status");
        let output = match self
            .executor_round_trip(target, ssh_opts, &script, limit)
            .await?
        {
            None => {
                return Ok(TransactionObservation::Unreachable(format!(
                    "no status within {}s",
                    limit.as_secs()
                )));
            }
            Some(output) => output,
        };
        if output.status.code() == Some(255) {
            return Ok(TransactionObservation::Unreachable(format!(
                "ssh to {} exited with {}",
                target.ssh_destination(),
                output.status
            )));
        }
        if !output.status.success() {
            bail!(
                "Executor on {name} could not report transaction {id}: ssh {} '{}' exited with {}",
                target.ssh_destination(),
                script,
                output.status
            );
        }
        let stdout = String::from_utf8(output.stdout)
            .into_diagnostic()
            .wrap_err_with(|| {
                format!("Executor on {name} returned a status that is not valid UTF-8")
            })?;
        let status: serde_json::Value = serde_json::from_str(&stdout)
            .into_diagnostic()
            .wrap_err_with(|| format!("Executor on {name} returned a malformed status"))?;
        Ok(TransactionObservation::Decision(
            TransactionDecision::from_status(&status, id, name)?,
        ))
    }

    /// Ask the target to confirm the transaction and read its reply.
    ///
    /// The executor persists that state before it answers, so a reply that
    /// proves success is the result; an unanswered round trip is left to a
    /// status read.
    async fn confirm_transaction(
        &self,
        target: &SshTarget,
        ssh_opts: &[String],
        name: &str,
        executable: &str,
        id: &str,
        limit: std::time::Duration,
    ) -> Result<bool> {
        let script = format!("{executable} confirm {}", shell_quote(&id));
        let output = match self
            .executor_round_trip(target, ssh_opts, &script, limit)
            .await?
        {
            None => return Ok(false),
            Some(output) => output,
        };
        if output.status.code() == Some(255) {
            return Ok(false);
        }
        if !output.status.success() {
            bail!(
                "Executor on {name} could not confirm transaction {id}: ssh {} '{}' exited with {}",
                target.ssh_destination(),
                script,
                output.status
            );
        }
        let reply: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or(serde_json::Value::Null);
        Ok(transaction_confirmation(&reply, id))
    }

    async fn executor_ssh_capture(
        &self,
        target: &SshTarget,
        ssh_opts: &[String],
        script: &str,
    ) -> Result<String> {
        tokio::time::timeout(
            MACHINE_SSH_TIMEOUT,
            self.ssh_run_capture(target, ssh_opts, script),
        )
        .await
        .map_err(|_| {
            miette!("Timed out observing the remote executor; activation may still be running")
        })?
    }

    /// Build a single machine role using the existing `devenv build` path.
    async fn build_machine_role(&self, name: &str, role: &str) -> Result<PathBuf> {
        let attr = format!("machines.{name}.build.{role}");
        let mut results = self.build(std::slice::from_ref(&attr)).await?;
        let (_built_attr, path) = results.pop().ok_or_else(|| {
            miette!("devenv build {attr} produced no output paths (internal error)")
        })?;
        Ok(path)
    }

    async fn nix_copy(
        &self,
        target: &SshTarget,
        store_path: &Path,
        user_ssh_opts: &[String],
    ) -> Result<()> {
        let uri = target.nix_copy_uri();
        let mut cmd = process::Command::new("nix");
        cmd.arg("copy")
            .arg("--to")
            .arg(&uri)
            .arg(store_path)
            .env("NIX_SSHOPTS", nix_ssh_opts_env(user_ssh_opts))
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        let status = cmd
            .status()
            .await
            .into_diagnostic()
            .wrap_err("Failed to spawn nix copy")?;
        if !status.success() {
            bail!(
                "nix copy --to {uri} {} exited with {status}",
                store_path.display()
            );
        }
        Ok(())
    }

    async fn ssh_run(
        &self,
        target: &SshTarget,
        user_ssh_opts: &[String],
        script: &str,
    ) -> Result<()> {
        let status = self.ssh_status(target, user_ssh_opts, script).await?;
        if !status.success() {
            bail!(
                "ssh {} '{}' exited with {status}",
                target.ssh_destination(),
                script
            );
        }
        Ok(())
    }

    async fn ssh_status(
        &self,
        target: &SshTarget,
        user_ssh_opts: &[String],
        script: &str,
    ) -> Result<std::process::ExitStatus> {
        let mut cmd = process::Command::new("ssh");
        for opt in ssh_opts_argv(user_ssh_opts) {
            cmd.arg(opt);
        }
        if let Some(port) = target.port() {
            cmd.arg("-p").arg(port.to_string());
        }
        cmd.arg(target.ssh_destination()).arg(script);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        let status = cmd
            .status()
            .await
            .into_diagnostic()
            .wrap_err("Failed to spawn ssh")?;
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn image_plans_preserve_legacy_plan_compatibility() {
        let mut plan = serde_json::json!({
            "version": 4, "scope": "fleet", "machines": {"dev": {
                "target": null, "sshOpts": [], "system": "x86_64-linux",
                "nixos": null, "nixDarwin": null,
                "homeManager": "/nix/store/00000000000000000000000000000000-home"
            }}
        });
        assert!(super::MachinePlan::parse(&plan.to_string()).is_ok());
        plan["version"] = 5.into();
        let parsed = super::MachinePlan::parse(&plan.to_string()).unwrap();
        assert!(parsed.machines["dev"].image.is_none());
        assert!(super::MachinePlan::parse(&serde_json::to_string(&parsed).unwrap()).is_ok());
        // An image identity must have a NixOS role and cannot be smuggled
        // into the old schema.
        plan["machines"]["dev"]["image"] = "amazon".into();
        assert!(super::MachinePlan::parse(&plan.to_string()).is_err());
        plan["version"] = 4.into();
        assert!(super::MachinePlan::parse(&plan.to_string()).is_err());
    }

    fn image_machine() -> super::MachineMeta {
        serde_json::from_value(serde_json::json!({
            "system": "x86_64-linux",
            "systems": ["x86_64-linux", "aarch64-linux"],
            "imageFormats": ["amazon", "google-compute"],
            "target": {"host": "root@example.com", "sshOpts": []},
            "hasNixos": true, "hasNixDarwin": false,
            "hasHomeManager": false, "copyHostKeys": false
        }))
        .unwrap()
    }

    #[test]
    fn image_builders_require_a_concrete_target_system() {
        let mut machine = image_machine();
        let mut meta = BTreeMap::from([("dev".to_owned(), machine.clone())]);
        let error = resolve_builders_config(&meta, &HashSet::new()).unwrap_err();
        assert!(error.to_string().contains("target.system"));
        machine.target.system = Some("aarch64-linux".into());
        meta.insert("dev".to_owned(), machine);
        let builders = resolve_builders_config(&meta, &HashSet::new())
            .unwrap()
            .unwrap();
        assert!(builders.ends_with(" aarch64-linux"));
        assert!(!builders.contains("x86_64-linux"));
    }

    #[test]
    fn image_selection_expands_and_filters_matrix() {
        let meta = std::collections::BTreeMap::from([("dev".to_owned(), image_machine())]);
        let all = super::select_machine_images(&meta, None, None, None).unwrap();
        assert_eq!(all.len(), 4);
        assert!(all.contains(&(
            "dev".into(),
            "aarch64-linux".into(),
            "google-compute".into()
        )));
        assert_eq!(
            super::select_machine_images(&meta, None, None, Some("amazon"))
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            super::select_machine_images(&meta, None, Some("aarch64-linux"), None)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            super::select_machine_images(&meta, Some("dev"), Some("aarch64-linux"), Some("amazon"))
                .unwrap(),
            vec![("dev".into(), "aarch64-linux".into(), "amazon".into())]
        );
        assert!(super::select_machine_images(&meta, None, Some("aarch64-darwin"), None).is_err());
        assert!(super::select_machine_images(&meta, None, None, Some("azure")).is_err());
        assert!(super::select_machine_images(&meta, Some("missing"), None, None).is_err());
    }

    #[test]
    fn image_selection_requires_machine_when_ambiguous() {
        let mut meta = std::collections::BTreeMap::new();
        assert!(super::select_machine_images(&meta, None, None, None).is_err());
        meta.insert("dev".to_owned(), image_machine());
        meta.insert("other".to_owned(), image_machine());
        assert!(super::select_machine_images(&meta, None, None, None).is_err());
        assert_eq!(
            super::select_machine_images(&meta, Some("dev"), None, None)
                .unwrap()
                .len(),
            4
        );
        meta.get_mut("dev").unwrap().image_formats.clear();
        assert!(super::select_machine_images(&meta, Some("dev"), None, None).is_err());
    }

    #[test]
    fn image_deployment_requires_one_configured_combination() {
        let mut machine = image_machine();
        assert!(machine.deployment_image("dev").is_err());
        machine.target.system = Some("aarch64-linux".into());
        assert!(machine.deployment_image("dev").is_err());
        machine.target.image = Some("amazon".into());
        assert_eq!(
            machine.deployment_image("dev").unwrap().as_deref(),
            Some("amazon")
        );
        machine.target.image = Some("azure".into());
        assert!(machine.deployment_image("dev").is_err());
        machine.target.image = None;
        machine.target.system = None;
        machine.systems = vec!["aarch64-linux".into()];
        machine.image_formats = vec!["google-compute".into()];
        assert_eq!(
            machine.deployment_image("dev").unwrap().as_deref(),
            Some("google-compute")
        );
        machine.target.system = Some("x86_64-linux".into());
        assert!(machine.deployment_image("dev").is_err());
    }

    #[test]
    fn preview_observation_preserves_profile_drift_and_deduplicates_closure() {
        let running = "/nix/store/00000000000000000000000000000000-system";
        let profile = "/nix/store/11111111111111111111111111111111-system";
        let (observed, selected, closure) = super::parse_plan_observation(&format!(
            "devenv-machine-plan-v1\n{running}\n{profile}\n{running}\n{running}\n"
        ))
        .unwrap();
        assert_eq!(observed, running);
        assert_eq!(selected, profile);
        assert_eq!(closure.len(), 1);
    }

    #[test]
    fn preview_rejects_incomplete_or_invalid_target_observations() {
        let system = "/nix/store/00000000000000000000000000000000-system";
        for response in [
            String::new(),
            format!("login banner\ndevenv-machine-plan-v1\n{system}\n{system}\n{system}\n"),
            format!("devenv-machine-plan-v1\n{system}\n{system}\n"),
            format!("devenv-machine-plan-v1\n/tmp/system\n{system}\n{system}\n"),
            format!("devenv-machine-plan-v1\n{system}\n{system}\n{system}\nnot-a-store-path\n"),
        ] {
            assert!(
                super::parse_plan_observation(&response).is_err(),
                "{response:?}"
            );
        }
    }

    #[test]
    fn preview_validates_nix_store_path_boundaries() {
        for path in [
            "/nix/store/00000000000000000000000000000000-",
            "/nix/store/0000000000000000000000000000000-system",
            "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-system",
            "/nix/store/00000000000000000000000000000000-system/child",
            "/nix/store/00000000000000000000000000000000-system with spaces",
        ] {
            assert!(super::validate_plan_store_path(path).is_err(), "{path}");
        }
        assert!(
            super::validate_plan_store_path(
                "/nix/store/00000000000000000000000000000000-libfoo-1.0+dev"
            )
            .is_ok()
        );
    }
    use super::*;

    #[test]
    fn parse_user_host() {
        let t = SshTarget::parse("root@laptop.local").unwrap();
        assert_eq!(t.user.as_deref(), Some("root"));
        assert_eq!(t.host, "laptop.local");
        assert_eq!(t.port, None);
        assert_eq!(t.ssh_destination(), "root@laptop.local");
        assert_eq!(t.nix_copy_uri(), "ssh://root@laptop.local");
    }

    #[test]
    fn parse_user_host_port() {
        let t = SshTarget::parse("admin@host.example.com:2222").unwrap();
        assert_eq!(t.user.as_deref(), Some("admin"));
        assert_eq!(t.host, "host.example.com");
        assert_eq!(t.port, Some(2222));
        assert_eq!(t.ssh_destination(), "admin@host.example.com");
        assert_eq!(t.nix_copy_uri(), "ssh://admin@host.example.com:2222");
    }

    #[test]
    fn parse_ssh_uri() {
        let t = SshTarget::parse("ssh://root@192.0.2.10:22").unwrap();
        assert_eq!(t.user.as_deref(), Some("root"));
        assert_eq!(t.host, "192.0.2.10");
        assert_eq!(t.port, Some(22));
    }

    #[test]
    fn parse_bracketed_ipv6() {
        let t = SshTarget::parse("root@[2001:db8::1]").unwrap();
        assert_eq!(t.user.as_deref(), Some("root"));
        assert_eq!(t.host, "[2001:db8::1]");
        assert_eq!(t.port, None);
        assert_eq!(t.ssh_destination(), "root@[2001:db8::1]");
        assert_eq!(t.nix_copy_uri(), "ssh://root@[2001:db8::1]");
    }

    #[test]
    fn parse_bracketed_ipv6_with_port() {
        let t = SshTarget::parse("ssh://root@[2001:db8::1]:2222").unwrap();
        assert_eq!(t.user.as_deref(), Some("root"));
        assert_eq!(t.host, "[2001:db8::1]");
        assert_eq!(t.port, Some(2222));
        assert_eq!(t.ssh_destination(), "root@[2001:db8::1]");
        assert_eq!(t.nix_copy_uri(), "ssh://root@[2001:db8::1]:2222");
    }

    #[test]
    fn parse_no_user() {
        let t = SshTarget::parse("host.example.com").unwrap();
        assert_eq!(t.user, None);
        assert_eq!(t.host, "host.example.com");
        assert_eq!(t.ssh_destination(), "host.example.com");
        assert_eq!(t.nix_copy_uri(), "ssh://host.example.com");
    }

    #[test]
    fn parse_rejects_empty() {
        assert!(SshTarget::parse("").is_err());
        assert!(SshTarget::parse("   ").is_err());
    }

    #[test]
    fn parse_rejects_bad_port() {
        assert!(SshTarget::parse("root@host:notaport").is_err());
        assert!(SshTarget::parse("root@host:999999").is_err());
    }

    #[test]
    fn parse_rejects_empty_host() {
        assert!(SshTarget::parse("root@").is_err());
        assert!(SshTarget::parse("root@:22").is_err());
    }

    #[test]
    fn ssh_opts_argv_places_configured_values_before_defaults() {
        let user = vec!["-o".to_string(), "IdentitiesOnly=yes".to_string()];
        let argv = ssh_opts_argv(&user);
        assert_eq!(argv[0], "-o");
        assert_eq!(argv[1], "IdentitiesOnly=yes");
        assert_eq!(argv[2], "-o");
        assert_eq!(argv[3], "StrictHostKeyChecking=accept-new");
        assert_eq!(argv[4], "-o");
        assert_eq!(argv[5], "ConnectTimeout=10");
    }

    #[test]
    fn sensitive_install_ssh_policy_cannot_be_weakened_by_machine_options() {
        let user = vec!["-o".to_string(), "StrictHostKeyChecking=no".to_string()];
        let configured = sensitive_install_ssh_opts(&user);
        let argv = ssh_opts_argv(&configured);

        assert_eq!(&argv[0..2], ["-o", "StrictHostKeyChecking=yes"]);
        assert!(
            argv.windows(2)
                .any(|pair| pair == ["-o", "ClearAllForwardings=yes"])
        );
        assert!(argv.windows(2).any(|pair| pair == ["-o", "SendEnv=-*"]));
        let insecure_position = argv
            .iter()
            .position(|arg| arg == "StrictHostKeyChecking=no")
            .unwrap();
        assert!(insecure_position > 1);
    }

    #[test]
    fn duplicate_install_machine_names_are_rejected() {
        let names = vec![
            "server".to_string(),
            "database".to_string(),
            "server".to_string(),
            "server".to_string(),
        ];
        let error = validate_unique_machine_names(&names, "install").unwrap_err();
        assert!(error.to_string().contains("Duplicate machine name(s)"));
        assert!(error.to_string().contains("server"));
        assert!(
            validate_unique_machine_names(
                &["server".to_string(), "database".to_string()],
                "install"
            )
            .is_ok()
        );
    }

    #[test]
    fn duplicate_deploy_machine_names_are_rejected() {
        let error =
            validate_unique_machine_names(&["server".to_string(), "server".to_string()], "deploy")
                .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Duplicate machine name(s) in deploy request")
        );
        assert!(error.to_string().contains("server"));
    }

    #[test]
    fn target_secretspec_ssh_removes_workstation_selectors() {
        use std::ffi::OsStr;

        let mut cmd = process::Command::new("ssh");
        clear_target_secretspec_local_env(&mut cmd);
        for name in TARGET_SECRETSPEC_LOCAL_ENV {
            assert!(
                cmd.as_std()
                    .get_envs()
                    .any(|(key, value)| { key == OsStr::new(name) && value.is_none() })
            );
        }
    }

    #[test]
    fn boot_transition_does_not_accept_the_old_ssh_endpoint() {
        assert!(!boot_change_observed("old", Some("old"), false));
        assert!(boot_change_observed("old", Some("new"), false));
        assert!(!boot_change_observed("old", None, false));
        assert!(boot_change_observed("old", None, true));
    }

    #[cfg(unix)]
    #[test]
    fn reboot_status_propagates_remote_failures() {
        use std::os::unix::process::ExitStatusExt;

        assert_eq!(
            classify_reboot_ssh_status(&std::process::ExitStatus::from_raw(0)),
            RebootSshOutcome::Accepted
        );
        assert_eq!(
            classify_reboot_ssh_status(&std::process::ExitStatus::from_raw(23 << 8)),
            RebootSshOutcome::Rejected
        );
        assert_eq!(
            classify_reboot_ssh_status(&std::process::ExitStatus::from_raw(255 << 8)),
            RebootSshOutcome::VerifyTransition
        );
    }

    #[test]
    fn nixos_facter_uses_implicit_json_stdout() {
        assert_eq!(NIXOS_FACTER_COMMAND, "nixos-facter");
        assert!(!NIXOS_FACTER_COMMAND.contains("--json"));
    }

    #[test]
    fn every_selected_local_file_phase_enables_sensitive_ssh_policy() {
        let disko = HashSet::from([InstallPhase::Disko]);
        let install = HashSet::from([InstallPhase::Install]);

        assert!(install_transmits_local_files(&disko, true, false, false));
        assert!(install_transmits_local_files(&install, false, true, false));
        assert!(install_transmits_local_files(&install, false, false, true));
        assert!(!install_transmits_local_files(&disko, false, true, true));
        assert!(!install_transmits_local_files(&install, true, false, false));
    }

    #[test]
    fn shell_quote_escapes_values() {
        assert_eq!(shell_quote("/tmp/luks.key"), "'/tmp/luks.key'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("ada's key"), r"'ada'\''s key'");
        assert_eq!(shell_quote("/tmp/k; rm -rf /mnt"), "'/tmp/k; rm -rf /mnt'");
        assert_eq!(shell_quote("$(whoami)"), "'$(whoami)'");
    }

    #[test]
    fn nix_darwin_activation_escalates_non_root_targets() {
        let script = nix_darwin_activation_script(Path::new("/nix/store/test-darwin-system"));
        assert!(script.contains("if [ \"$(id -u)\" -eq 0 ]"));
        assert!(script.contains("sudo -H -- \"$nix_env\""));
        assert!(script.contains("sudo -H -- /usr/bin/env HOME=/var/root"));
        assert!(script.contains("/nix/var/nix/profiles/system"));
        assert!(script.contains("$p/activate"));
    }

    #[test]
    fn target_file_path_rejects_escape_and_relative_paths() {
        assert!(validate_target_file_path("/var/lib/app/key").is_ok());
        assert!(validate_target_file_path("relative/key").is_err());
        assert!(validate_target_file_path("/").is_err());
        assert!(validate_target_file_path("/var/lib/../../etc/shadow").is_err());
        assert!(validate_target_file_path("/var/lib/key\nname").is_err());
    }

    #[test]
    fn bootstrap_file_metadata_is_restricted() {
        assert!(validate_file_owner("0:0").is_ok());
        assert!(validate_file_owner("1000:100").is_ok());
        assert!(validate_file_owner("root:root").is_err());
        assert!(validate_file_owner("--reference=/etc/passwd").is_err());
        assert!(validate_file_mode("600").is_ok());
        assert!(validate_file_mode("0600").is_ok());
        assert!(validate_file_mode("u=rw").is_err());
        assert!(validate_file_mode("0888").is_err());
        assert!(validate_secret_file_mode("0400").is_ok());
        assert!(validate_secret_file_mode("0600").is_ok());
        assert!(validate_secret_file_mode("0640").is_ok());
        assert!(validate_secret_file_mode("0660").is_err());
        assert!(validate_secret_file_mode("0644").is_err());
        assert!(validate_secret_file_mode("0700").is_err());
        assert!(validate_secret_file_mode("4600").is_err());
    }

    #[test]
    fn nix_ssh_opts_env_shell_quotes_each_argv_token() {
        let user = vec![
            "-o".to_string(),
            "ProxyCommand=ssh -W %h:%p bastion".to_string(),
            "-i".to_string(),
            "/tmp/team's identity".to_string(),
        ];
        let env = nix_ssh_opts_env(&user);
        assert_eq!(
            env,
            r#"'-o' 'PermitLocalCommand=yes' '-o' 'LocalCommand=echo started' '-o' 'ProxyCommand=ssh -W %h:%p bastion' '-i' '/tmp/team'\''s identity' '-o' 'StrictHostKeyChecking=accept-new' '-o' 'ConnectTimeout=10'"#
        );
    }

    #[test]
    fn nix_ssh_handshake_overrides_sensitive_install_policy_and_custom_local_command() {
        let user = vec![
            "-o".to_string(),
            "LocalCommand=touch /tmp/unwanted".to_string(),
        ];
        let configured = sensitive_install_ssh_opts(&user);
        let env = nix_ssh_opts_env(&configured);
        assert!(env.starts_with("'-o' 'PermitLocalCommand=yes' '-o' 'LocalCommand=echo started' "));
        assert!(env.contains("'StrictHostKeyChecking=yes'"));
        assert!(env.contains("'ClearAllForwardings=yes'"));
        assert!(env.contains("'SendEnv=-*'"));

        let direct = ssh_opts_argv(&configured);
        assert!(direct.iter().any(|opt| opt == "PermitLocalCommand=no"));
        assert!(!direct.iter().any(|opt| opt == "PermitLocalCommand=yes"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn install_file_receiver_supports_root_and_replaces_only_after_complete_payload() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use tokio::io::AsyncWriteExt;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("var/lib/app/key");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"old-secret").unwrap();
        let root_metadata = std::fs::metadata(root.path()).unwrap();
        let owner = format!("{}:{}", root_metadata.uid(), root_metadata.gid());
        let script = install_file_receiver_script("/", target.to_str().unwrap(), "0600", &owner);

        let payload = b"complete\0binary\nsecret";
        let mut child = process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(format!("{}\n", payload.len()).as_bytes())
            .await
            .unwrap();
        stdin.write_all(payload).await.unwrap();
        stdin.shutdown().await.unwrap();
        drop(stdin);
        let output = child.wait_with_output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn install_file_receiver_rejects_truncation_and_preserves_old_value() {
        use std::os::unix::fs::MetadataExt;
        use tokio::io::AsyncWriteExt;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("var/lib/app/key");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"old-secret").unwrap();
        let root_metadata = std::fs::metadata(root.path()).unwrap();
        let owner = format!("{}:{}", root_metadata.uid(), root_metadata.gid());
        let script = install_file_receiver_script(
            root.path().to_str().unwrap(),
            target.to_str().unwrap(),
            "0600",
            &owner,
        );

        let payload = b"partial";
        let mut child = process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(format!("{}\n", payload.len() + 5).as_bytes())
            .await
            .unwrap();
        stdin.write_all(payload).await.unwrap();
        stdin.shutdown().await.unwrap();
        drop(stdin);
        let status = child.wait().await.unwrap();

        assert!(!status.success());
        assert_eq!(std::fs::read(&target).unwrap(), b"old-secret");
        assert!(
            std::fs::read_dir(target.parent().unwrap())
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".devenv-secret."))
        );
    }

    #[test]
    fn target_manifest_flattens_inheritance_and_preserves_native_policy() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("secretspec.toml");
        std::fs::write(
            &path,
            r#"
[project]
name = "machine-test"
revision = "1.0"
require_reason = false

[profiles.default]
BOOTSTRAP_KEY = { description = "bootstrap key", providers = ["remote"] }
UNRELATED = { description = "kept for composition semantics", required = false }

[profiles.production]
BOOTSTRAP_KEY = { description = "production bootstrap key" }

[profiles.development]
DEV_ONLY = { description = "development only" }

[providers]
remote = "env"

[scopes.bootstrap]
secrets = ["BOOTSTRAP_KEY"]
"#,
        )
        .unwrap();

        let manifest =
            target_secretspec_manifest(&path, Some("production"), ["BOOTSTRAP_KEY".to_string()])
                .unwrap();
        let manifest = String::from_utf8(manifest).unwrap();
        let parsed: secretspec::__private::Config = manifest.parse().unwrap();

        assert!(parsed.project.extends.is_none());
        assert_eq!(
            parsed.scopes.as_ref().unwrap()["bootstrap"].secrets,
            vec!["BOOTSTRAP_KEY"]
        );
        assert!(parsed.profiles.contains_key("default"));
        assert!(parsed.profiles.contains_key("production"));
        assert!(parsed.profiles.contains_key("development"));
        assert_eq!(
            parsed.profiles["default"].secrets["BOOTSTRAP_KEY"].as_path,
            Some(true)
        );
        assert_eq!(
            parsed.profiles["production"].secrets["BOOTSTRAP_KEY"].as_path,
            Some(true)
        );
        assert!(parsed.profiles["default"].secrets.contains_key("UNRELATED"));
    }

    #[test]
    fn target_manifest_rejects_undeclared_reference() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("secretspec.toml");
        std::fs::write(
            &path,
            r#"
[project]
name = "machine-test"
revision = "1.0"
require_reason = false

[profiles.default]
DECLARED = { description = "declared" }
"#,
        )
        .unwrap();

        let error = target_secretspec_manifest(&path, Some("default"), ["MISSING".to_string()])
            .expect_err("an undeclared target secret must fail before installation");
        assert!(
            error
                .to_string()
                .contains("does not declare bootstrap secret")
        );
    }

    #[test]
    fn target_resolution_can_defer_provider_and_profile_selection() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("secretspec.toml");
        std::fs::write(
            &path,
            r#"
[project]
name = "machine-test"
revision = "1.0"
require_reason = false

[profiles.default]
BOOTSTRAP_KEY = { description = "default bootstrap key" }

[profiles.production]
BOOTSTRAP_KEY = { description = "production bootstrap key", providers = ["remote"] }

[providers]
remote = "awssm"
"#,
        )
        .unwrap();

        let manifest =
            target_secretspec_manifest(&path, None, ["BOOTSTRAP_KEY".to_string()]).unwrap();
        let parsed: secretspec::__private::Config =
            String::from_utf8(manifest).unwrap().parse().unwrap();
        assert_eq!(
            parsed.profiles["default"].secrets["BOOTSTRAP_KEY"].as_path,
            Some(true)
        );
        assert_eq!(
            parsed.profiles["production"].secrets["BOOTSTRAP_KEY"].as_path,
            Some(true)
        );

        let script = target_secretspec_installer_script(
            "/mnt",
            Path::new("/run/current-system/sw/bin/secretspec"),
            "server",
            None,
            None,
            &[BootstrapSecret {
                target: "/var/lib/app/key".to_string(),
                secret: "BOOTSTRAP_KEY".to_string(),
                owner: "0:0".to_string(),
                mode: "0600".to_string(),
            }],
        );
        assert!(!script.contains("--profile"));
        assert!(!script.contains("--provider"));
        assert!(script.contains("PATH=$(dirname -- \"$resolver\"):$PATH"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn target_resolver_installs_exact_bytes_and_cleans_temporary_files() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use tokio::io::AsyncWriteExt;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("var/lib/app/key");
        let resolver = root.path().join("fake-secretspec");
        std::fs::write(
            &resolver,
            "#!/bin/sh\nset -eu\nout=$(mktemp)\nprintf 'target\\000resolved\\nsecret' >\"$out\"\nprintf '%s\\n' \"$out\"\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&resolver).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&resolver, permissions).unwrap();
        let root_metadata = std::fs::metadata(root.path()).unwrap();
        let owner = format!("{}:{}", root_metadata.uid(), root_metadata.gid());
        let secrets = vec![BootstrapSecret {
            target: "/var/lib/app/key".to_string(),
            secret: "BOOTSTRAP_KEY".to_string(),
            owner,
            mode: "0600".to_string(),
        }];
        let script = target_secretspec_installer_script(
            root.path().to_str().unwrap(),
            &resolver,
            "server",
            Some("production"),
            Some("env"),
            &secrets,
        );
        assert!(script.contains("--profile 'production'"));
        assert!(script.contains("--provider 'env'"));

        let manifest = b"non-secret manifest";
        let mut child = process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(format!("{}\n", manifest.len()).as_bytes())
            .await
            .unwrap();
        stdin.write_all(manifest).await.unwrap();
        stdin.shutdown().await.unwrap();
        drop(stdin);
        let output = child.wait_with_output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"target\0resolved\nsecret");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn kexec_url_x86() {
        let url = kexec_url("x86_64-linux").unwrap();
        assert!(url.contains("x86_64-linux"));
        assert!(url.starts_with("https://"));
        assert!(url.contains("nixos-images"));
    }

    #[test]
    fn kexec_url_aarch64() {
        let url = kexec_url("aarch64-linux").unwrap();
        assert!(url.contains("aarch64-linux"));
    }

    #[test]
    fn kexec_url_unsupported() {
        assert!(kexec_url("aarch64-darwin").is_err());
        assert!(kexec_url("x86_64-darwin").is_err());
    }

    #[test]
    fn validate_machine_names() {
        assert!(validate_machine_name("web1").is_ok());
        assert!(validate_machine_name("db-primary").is_ok());
        assert!(validate_machine_name("_scratch").is_ok());
        assert!(validate_machine_name("").is_err());
        assert!(validate_machine_name("foo.bar").is_err());
        assert!(validate_machine_name("foo;rm").is_err());
        assert!(validate_machine_name("1foo").is_err());
    }

    #[test]
    fn validate_kexec_urls() {
        assert!(validate_kexec_url("https://example.com/image.tar.gz").is_ok());
        assert!(validate_kexec_url("http://example.com/a/b.tar.gz").is_ok());
        assert!(validate_kexec_url("file:///tmp/foo").is_err());
        assert!(validate_kexec_url("https://example.com/$(whoami)").is_err());
        assert!(validate_kexec_url("https://example.com/x;rm").is_err());
        assert!(validate_kexec_url("https://example.com/x y").is_err());
    }

    #[test]
    fn host_facts_parse_root() {
        let output = "user=0\nhas_tar=1\nhas_curl=1\n";
        let facts = HostFacts::parse(output);
        assert_eq!(facts.uid, Some(0));
        assert!(facts.has_tar);
        assert!(facts.has_curl);
    }

    #[test]
    fn host_facts_parse_non_root() {
        let output = "user=1000\nhas_tar=1\nhas_curl=0\n";
        let facts = HostFacts::parse(output);
        assert_eq!(facts.uid, Some(1000));
        assert!(facts.has_tar);
        assert!(!facts.has_curl);
    }

    #[test]
    fn host_facts_parse_empty_fails_closed() {
        let facts = HostFacts::parse("");
        assert_eq!(facts.uid, None);
        assert!(!facts.has_tar);
        assert!(!facts.has_curl);
    }

    #[test]
    fn host_facts_parse_malformed_uid() {
        let facts = HostFacts::parse("user=abc\nhas_tar=1\nhas_curl=1\n");
        assert_eq!(facts.uid, None);
    }

    #[test]
    fn host_facts_parse_extra_whitespace() {
        let output = "  user=0  \n  has_tar=1  \n  has_curl=1  \n";
        let facts = HostFacts::parse(output);
        assert_eq!(facts.uid, Some(0));
        assert!(facts.has_tar);
        assert!(facts.has_curl);
    }

    #[test]
    fn resolve_builders_config_empty() {
        let meta = BTreeMap::new();
        assert!(
            resolve_builders_config(&meta, &HashSet::new())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn opportunistic_cachix_lookup_only_runs_when_it_can_supply_a_missing_token() {
        let mut settings = SecretSettings {
            secretspec: Some(devenv_core::config::SecretspecConfig {
                enable: true,
                ..Default::default()
            }),
        };

        assert!(should_resolve_opportunistic_cachix_token(
            &settings, true, true, false
        ));
        assert!(!should_resolve_opportunistic_cachix_token(
            &settings, true, true, true
        ));
        assert!(!should_resolve_opportunistic_cachix_token(
            &settings, false, true, false
        ));
        assert!(!should_resolve_opportunistic_cachix_token(
            &settings, true, false, false
        ));

        settings.secretspec.as_mut().unwrap().cachix_auth_token =
            Some(devenv_core::config::CachixAuthToken::Enabled(false));
        assert!(!should_resolve_opportunistic_cachix_token(
            &settings, true, true, false
        ));
    }

    #[test]
    fn resolve_builders_config_with_targets() {
        let mut meta = BTreeMap::new();
        let machine = |host: Option<&str>, has_nixos: bool| MachineMeta {
            system: Some("x86_64-linux".to_string()),
            systems: vec![],
            image_formats: vec![],
            target: MachineTarget {
                system: None,
                image: None,
                host: host.map(str::to_string),
                ssh_opts: vec![],
            },
            has_nixos,
            has_nix_darwin: false,
            has_home_manager: !has_nixos,
            kexec_image: None,
            kexec_post_ssh_port: None,
            copy_host_keys: false,
            secretspec: MachineSecretspec::default(),
            bootstrap_secrets: Vec::new(),
            extra_files: BTreeMap::new(),
            encryption_keys: BTreeMap::new(),
        };
        meta.insert(
            "server".to_string(),
            machine(Some("root@server.example.com"), true),
        );
        meta.insert(
            "server-alias".to_string(),
            machine(Some("ssh://builder@SERVER.EXAMPLE.COM:2222"), true),
        );
        meta.insert(
            "other".to_string(),
            machine(Some("root@other.example.com"), true),
        );
        meta.insert("local".to_string(), machine(None, false));
        let config = resolve_builders_config(&meta, &HashSet::new())
            .unwrap()
            .unwrap();
        // Only machines with target.host are included.
        assert!(config.contains("ssh://root@server.example.com"));
        assert!(config.contains("x86_64-linux"));
        assert!(!config.contains("local"));

        // Selecting one machine excludes every alias for its physical host,
        // irrespective of SSH user, URI syntax, host case, or port.
        let excluded = selected_host_identities(&meta, &["server".to_string()]).unwrap();
        let config = resolve_builders_config(&meta, &excluded).unwrap().unwrap();
        assert!(!config.to_ascii_lowercase().contains("server.example.com"));
        assert!(config.contains("ssh://root@other.example.com"));
    }

    #[test]
    fn resolve_builders_config_rejects_target_ssh_opts() {
        let mut meta = BTreeMap::new();
        meta.insert(
            "builder".to_string(),
            MachineMeta {
                system: Some("x86_64-linux".to_string()),
                systems: vec![],
                image_formats: vec![],
                target: MachineTarget {
                    system: None,
                    image: None,
                    host: Some("builder-alias".to_string()),
                    ssh_opts: vec!["-o".to_string(), "ProxyJump=bastion".to_string()],
                },
                has_nixos: true,
                has_nix_darwin: false,
                has_home_manager: false,
                kexec_image: None,
                kexec_post_ssh_port: None,
                copy_host_keys: false,
                secretspec: MachineSecretspec::default(),
                bootstrap_secrets: Vec::new(),
                extra_files: BTreeMap::new(),
                encryption_keys: BTreeMap::new(),
            },
        );

        let error = resolve_builders_config(&meta, &HashSet::new()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("machines.builder.target.sshOpts")
        );
        assert!(error.to_string().contains("ssh_config Host alias"));
    }

    #[test]
    fn machine_host_identity_normalizes_equivalent_targets() {
        let identity = |target: &str| SshTarget::parse(target).unwrap().host_identity();

        assert_eq!(identity("server"), identity("ssh://root@SERVER.:22"));
        assert_eq!(
            identity("root@[2001:0db8:0:0:0:0:0:1]"),
            identity("builder@[2001:db8::1]:2222")
        );
    }

    fn transaction_status(id: &str, outcome: &str) -> serde_json::Value {
        serde_json::json!({ "version": 1, "id": id, "outcome": outcome })
    }

    fn decision(status: &serde_json::Value) -> super::TransactionDecision {
        super::TransactionDecision::from_status(status, "deployment-a", "server").unwrap()
    }

    #[test]
    fn transaction_status_separates_progress_from_decisions() {
        assert_eq!(
            decision(&serde_json::json!({
                "version": 1,
                "id": "deployment-a",
                "outcome": "pending",
                "phase": "switching",
            })),
            super::TransactionDecision::Pending
        );
        assert_eq!(
            decision(&serde_json::json!({
                "version": 1,
                "id": "deployment-a",
                "outcome": "pending",
                "phase": "awaiting-confirmation",
            })),
            super::TransactionDecision::AwaitingConfirmation
        );
        // While the target cannot observe the activation unit it reports the
        // transaction without a verdict; that is a gap, not a decision.
        assert_eq!(
            decision(&serde_json::json!({
                "version": 1,
                "id": "deployment-a",
                "outcome": "unknown",
                "observationError": "cannot observe activation service",
            })),
            super::TransactionDecision::Unknown(Some(
                "cannot observe activation service".to_string()
            ))
        );
        assert_eq!(
            decision(&transaction_status("deployment-a", "succeeded")),
            super::TransactionDecision::Succeeded
        );
        assert_eq!(
            decision(&serde_json::json!({
                "version": 1,
                "id": "deployment-a",
                "outcome": "rolled-back",
                "error": "activation failed",
            })),
            super::TransactionDecision::RolledBack("activation failed".to_string())
        );
        assert_eq!(
            decision(&transaction_status("deployment-a", "rolled-back")),
            super::TransactionDecision::RolledBack("deployment was not confirmed".to_string())
        );
    }

    #[test]
    fn transaction_status_fails_closed_on_unsupported_or_foreign_documents() {
        let rejected = |status: serde_json::Value| {
            super::TransactionDecision::from_status(&status, "deployment-a", "server").is_err()
        };

        assert!(rejected(transaction_status("deployment-b", "succeeded")));
        assert!(rejected(transaction_status("deployment-b", "unknown")));
        assert!(rejected(serde_json::json!({
            "version": 2,
            "id": "deployment-a",
            "outcome": "pending",
        })));
        assert!(rejected(serde_json::json!({
            "id": "deployment-a",
            "outcome": "pending",
        })));
        assert!(rejected(transaction_status("deployment-a", "wedged")));
        assert!(rejected(
            serde_json::json!({"version": 1, "id": "deployment-a"})
        ));
    }

    #[test]
    fn transaction_confirmation_accepts_only_this_transactions_success() {
        let confirmed =
            |reply: serde_json::Value| super::transaction_confirmation(&reply, "deployment-a");

        assert!(confirmed(serde_json::json!({
            "version": 1,
            "id": "deployment-a",
            "phase": "succeeded",
        })));
        // The executor only records success after the target-side checks ran,
        // so anything else must be read back instead of being trusted.
        assert!(!confirmed(serde_json::json!({
            "version": 1,
            "id": "deployment-b",
            "phase": "succeeded",
        })));
        assert!(!confirmed(serde_json::json!({
            "version": 2,
            "id": "deployment-a",
            "phase": "succeeded",
        })));
        assert!(!confirmed(serde_json::json!({
            "version": 1,
            "id": "deployment-a",
            "phase": "awaiting-confirmation",
        })));
        assert!(!confirmed(serde_json::json!({})));
    }

    #[test]
    fn observation_window_closes_before_a_stale_answer_is_used() {
        let now = tokio::time::Instant::now();
        let deadline = now + super::TRANSACTION_OBSERVATION_DEADLINE;

        assert!(
            super::transaction_observation_expired("deployment-a", "server", deadline, now, "none")
                .is_none()
        );
        let stale = super::transaction_observation_expired(
            "deployment-a",
            "server",
            deadline,
            now - super::TRANSACTION_OBSERVATION_GAP,
            "no status was observed",
        )
        .unwrap();
        assert!(format!("{stale}").contains("Lost observation"));
        let expired =
            super::transaction_observation_expired("deployment-a", "server", now, now, "none")
                .unwrap();
        assert!(format!("{expired}").contains("Timed out observing"));
    }
}
