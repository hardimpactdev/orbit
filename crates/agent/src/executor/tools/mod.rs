//! `tool.*`: optional host packages the Gateway manages on this node, and the signed apt repositories they come from.
//!
//! The Gateway owns intent: which Tools exist, who owns each package, which packages are protected and which versions are
//! pinned. Each action here carries out one whole step on the node and reports what it found and did, so the Gateway can
//! record it. Only the `apt` manager writes packages in this slice; `tool.scan` and `tool.manager_list` read every
//! manager (see [`crate::observer::packages`]).
//!
//! Ported from Orbit's Swamp tool programs and Ansible tasks (hardimpactdev/orbit `main`); see [`apt`] and
//! [`repository`].

pub mod apt;
pub mod release;
pub mod repository;
pub mod reserved;

use orbit_proto::ActionError;

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use orbit_host::apt::AptCandidateSource;
use orbit_host::{NodeSystem, System};
use orbit_proto::version::{Constraint, normalize_debian};
use serde::Deserialize;
use serde_json::{Value, json};

use super::processes::check::{self, Checked, Dependent, Failure, Revert, Timing, Wait};
use super::{Context, agent_install};
use apt::{Apt, Kind, confirmed_packages, held_packages, valid_package};
use repository::{Repository, SavedFile, restore_files};

/// One apt change at a time on this node: dpkg holds one lock, and a repository's preference must not change under a
/// running write.
static APT: Mutex<()> = Mutex::new(());

/// A failure with a stable code; `detail` names packages and paths, never a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    pub code: &'static str,
    pub detail: String,
}

impl ToolError {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }

    fn with_failed_revert(self, cause: Revert) -> Self {
        let (code, why) = match cause {
            Revert::Unavailable(why) => ("tool.rollback_unavailable", why),
            Revert::Failed(why) => ("tool.rollback_failed", why),
        };
        Self::new(code, format!("{}; switching back: {why}", self.detail))
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

/// Writes `bytes` to a new file beside `path` with `mode`, syncs it and moves it in place.
pub fn write_file(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let folder = path.parent().unwrap_or(Path::new("/"));
    fs::create_dir_all(folder)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = folder.join(format!(".{name}.{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temporary)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        fs::File::open(folder)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// One Tool as an action names it.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolInput {
    /// The Gateway's Tool id; echoed in `tool.converge` results.
    #[serde(default)]
    pub id: Option<u64>,
    pub manager: String,
    pub package: String,
    /// An exact version to install, or `null` for the manager's candidate.
    #[serde(default)]
    pub desired_version: Option<String>,
    /// A Composer range the installed version and the candidate must meet ([`orbit_proto::version`]). apt only.
    #[serde(default)]
    pub version_constraint: Option<String>,
    /// Whether Orbit owns the package on this node: it installed or adopted it.
    #[serde(default)]
    pub package_owned: bool,
    /// The repository the package comes from.
    #[serde(default)]
    pub repository: Option<Repository>,
    /// The packages of that repository Orbit owns, this one included once it is owned.
    #[serde(default)]
    pub repository_packages: Vec<String>,
    /// The repository a write leaves, with the owned packages that remain there.
    #[serde(default)]
    pub previous_repository: Option<RepositoryInput>,
    /// The confirmed repository differs from the requested one.
    #[serde(default)]
    pub repository_changed: bool,
    /// For the `release` manager: the pinned tarball, its SHA-256, the binary in it and an optional unit.
    #[serde(default)]
    pub release: Option<release::ReleaseInput>,
    /// The Processes on this node that run this Tool's program. A write that changes the Tool restarts and checks each,
    /// and switches the Tool back when one fails (see [`check::verify`]).
    #[serde(default)]
    pub processes: Vec<Dependent>,
}

impl ToolInput {
    fn validate(&self) -> Result<(), ToolError> {
        if self.manager != "apt" {
            return Err(ToolError::new(
                "tool.manager_unsupported",
                format!("the agent writes no {} packages", self.manager),
            ));
        }
        if self.release.is_some() {
            return Err(ToolError::new(
                "tool.package_invalid",
                "release is for the release manager",
            ));
        }
        if !valid_package(&self.package) {
            return Err(ToolError::new("tool.package_invalid", "package"));
        }
        if self
            .desired_version
            .as_deref()
            .is_some_and(|v| !apt::safe_version(v))
        {
            return Err(ToolError::new("tool.package_invalid", "desired_version"));
        }
        if !self.repository_packages.iter().all(|p| valid_package(p)) {
            return Err(ToolError::new(
                "tool.package_invalid",
                "repository_packages",
            ));
        }
        if let Some(repository) = &self.repository {
            repository.validate()?;
        }
        if let Some(previous) = &self.previous_repository {
            previous.repository.validate()?;
            if !previous
                .packages
                .iter()
                .all(|package| valid_package(package))
            {
                return Err(ToolError::new(
                    "tool.package_invalid",
                    "previous_repository.packages",
                ));
            }
            if self
                .repository
                .as_ref()
                .is_some_and(|repository| repository.name == previous.repository.name)
            {
                return Err(ToolError::new(
                    "tool.repository_invalid",
                    "previous and requested repositories are the same",
                ));
            }
        }
        Ok(())
    }

    fn switching_repository(&self) -> bool {
        self.repository_changed || self.previous_repository.is_some()
    }

    /// The Processes' unit names and health checks.
    pub(crate) fn validate_processes(&self, prefix: &str) -> Result<(), ToolError> {
        for process in &self.processes {
            process
                .validate(prefix)
                .map_err(|e| ToolError::new("tool.invalid", format!("processes: {e}")))?;
        }
        Ok(())
    }
}

fn parse<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, ActionError> {
    T::deserialize(params)
        .map_err(|e| ActionError::coded("tool.invalid", format_args!("invalid params: {e}")))
}

/// What restarts and checks a Tool's Processes after a write.
pub trait Checks {
    /// The Processes, each ready to restart and check.
    fn targets(&self, processes: &[Dependent]) -> Result<Vec<Box<dyn Checked + '_>>, ToolError>;
    fn wait(&self) -> &dyn Wait;
    fn timing(&self) -> Timing;
}

/// The node's Processes and the wall clock.
pub struct NodeChecks<'a> {
    ctx: &'a Context,
    clock: check::Clock,
}

impl<'a> NodeChecks<'a> {
    pub fn new(ctx: &'a Context) -> Self {
        Self {
            ctx,
            clock: check::Clock::new(),
        }
    }
}

impl Checks for NodeChecks<'_> {
    fn targets(&self, processes: &[Dependent]) -> Result<Vec<Box<dyn Checked + '_>>, ToolError> {
        super::processes::dependent_targets(self.ctx, processes)
            .map_err(|e| ToolError::new("tool.invalid", e.to_string()))
    }
    fn wait(&self) -> &dyn Wait {
        &self.clock
    }
    fn timing(&self) -> Timing {
        Timing::DEFAULT
    }
}

fn node_apt<'a>(
    ctx: &Context,
    system: &'a NodeSystem,
    checks: &'a dyn Checks,
) -> Apt<'a, NodeSystem> {
    Apt {
        system,
        root: PathBuf::from("/"),
        prefix: ctx.roles.prefix.clone(),
        checks,
        reserved: reserved::reserved(&ctx.roles),
    }
}

/// The Tool's Processes, each ready to restart and check. A write resolves them before it changes anything, so a
/// Process whose container is gone or stopped refuses the write (`tool.invalid`) and leaves the node as it was.
pub(crate) fn process_targets<'a, S: System>(
    apt: &Apt<'a, S>,
    input: &ToolInput,
) -> Result<Vec<Box<dyn Checked + 'a>>, ToolError> {
    if input.processes.is_empty() {
        return Ok(Vec::new());
    }
    apt.checks.targets(&input.processes)
}

/// Restarts and checks the Tool's Processes (from [`process_targets`]) after a write changed it; `revert` puts the
/// previous version back.
pub(crate) fn verify_processes<S: System>(
    apt: &Apt<'_, S>,
    input: &ToolInput,
    targets: &mut [Box<dyn Checked + '_>],
    revert: impl FnOnce() -> Result<(), Revert>,
) -> Result<(), ToolError> {
    if targets.is_empty() {
        return Ok(());
    }
    check::verify(targets, apt.checks.wait(), apt.checks.timing(), revert).map_err(|failed| {
        match failed {
            Failure::RolledBack { reason } => ToolError::new(
                "tool.upgrade_rolled_back",
                format!(
                    "{reason}; {} is back on its previous version",
                    input.package
                ),
            ),
            Failure::RollbackUnavailable { reason, why } => {
                ToolError::new("tool.rollback_unavailable", format!("{reason}; {why}"))
            }
            Failure::RollbackFailed { reason, why } => ToolError::new(
                "tool.rollback_failed",
                format!("{reason}; switching back: {why}"),
            ),
        }
    })
}

fn locked<T>(work: impl FnOnce() -> T) -> T {
    let _guard = APT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    work()
}

/// Params [`ToolInput`]. Installs a new Tool's package.
pub fn install_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let input: ToolInput = parse(params)?;
    if agent_install::is_agent(&input) {
        return agent_install::write(ctx, &input).map_err(ActionError::from);
    }
    let (system, checks) = (NodeSystem::new(), NodeChecks::new(ctx));
    locked(|| {
        write(
            &node_apt(ctx, &system, &checks),
            Kind::Install,
            &input,
            true,
        )
    })
    .map_err(ActionError::from)
}

/// Params [`ToolInput`]. Updates an owned Tool to its pin or the manager's candidate.
pub fn update_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let input: ToolInput = parse(params)?;
    if agent_install::is_agent(&input) {
        return agent_install::write(ctx, &input).map_err(ActionError::from);
    }
    let (system, checks) = (NodeSystem::new(), NodeChecks::new(ctx));
    locked(|| write(&node_apt(ctx, &system, &checks), Kind::Update, &input, true))
        .map_err(ActionError::from)
}

/// Params [`ToolInput`], with `repository_packages` the owned members that stay. Removes an owned Tool's package.
pub fn remove_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let input: ToolInput = parse(params)?;
    let (system, checks) = (NodeSystem::new(), NodeChecks::new(ctx));
    locked(|| remove(&node_apt(ctx, &system, &checks), &input)).map_err(ActionError::from)
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepositoryInput {
    pub repository: Repository,
    /// The packages of the repository Orbit owns on this node.
    #[serde(default)]
    pub packages: Vec<String>,
}

/// Params [`RepositoryInput`]. Publishes a signed apt repository.
pub fn apt_repository_add_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let input: RepositoryInput = parse(params)?;
    let (system, checks) = (NodeSystem::new(), NodeChecks::new(ctx));
    locked(|| node_apt(ctx, &system, &checks).publish(&input.repository, &input.packages))
        .map(|published| json!(published))
        .map_err(ActionError::from)
}

#[derive(Debug, Deserialize)]
pub struct RemoveRepositoryInput {
    pub name: String,
}

/// Params `{"name"}`. Removes a repository's source, keyring, preference and login.
pub fn apt_repository_remove_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let input: RemoveRepositoryInput = parse(params)?;
    let (system, checks) = (NodeSystem::new(), NodeChecks::new(ctx));
    locked(|| node_apt(ctx, &system, &checks).unpublish(&input.name)).map_err(ActionError::from)
}

#[derive(Debug, Deserialize)]
pub struct ConvergeInput {
    #[serde(default)]
    pub repositories: Vec<RepositoryInput>,
    #[serde(default)]
    pub tools: Vec<ToolInput>,
    #[serde(default)]
    pub removed_repositories: Vec<String>,
}

/// Params [`ConvergeInput`]. Publishes each repository, then makes each registered Tool match, then removes each named
/// repository. Each part is judged on its own; the action fails only on input outside its shape. The agent Tool comes
/// last, so its swap, which starts after the answer, never cuts another Tool's write; its result is last in `tools`.
pub fn converge_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let mut input: ConvergeInput = parse(params)?;
    let (agents, tools) = input
        .tools
        .drain(..)
        .partition::<Vec<_>, _>(agent_install::is_agent);
    input.tools = tools;
    let (system, checks) = (NodeSystem::new(), NodeChecks::new(ctx));
    let mut out = locked(|| converge(&node_apt(ctx, &system, &checks), &input))?;
    for (index, tool) in agents.iter().enumerate() {
        let result = if index > 0 {
            Err(ToolError::new(
                "tool.invalid",
                "a node has one agent Tool; this converge names it twice",
            ))
        } else {
            agent_install::write(ctx, tool)
        };
        let entry = match result {
            Ok(mut value) => {
                if value["outcome"] == "applied" {
                    out["changed"] = json!(out["changed"].as_u64().unwrap_or(0) + 1);
                }
                value["id"] = json!(tool.id);
                value
            }
            Err(e) => json!({
                "id": tool.id, "package": tool.package, "manager": tool.manager,
                "status": "failed", "error_code": e.code, "error": orbit_redact::redact_credentials(&e.detail),
            }),
        };
        if let Some(list) = out["tools"].as_array_mut() {
            list.push(entry);
        }
    }
    Ok(out)
}

pub fn converge<S: System>(apt: &Apt<'_, S>, input: &ConvergeInput) -> Result<Value, String> {
    let mut failed_repositories = Vec::new();
    let mut repositories = Vec::new();
    for entry in &input.repositories {
        let name = entry.repository.name.clone();
        match apt.publish(&entry.repository, &entry.packages) {
            Ok(published) => repositories.push(
                json!({"name": name, "status": "ready", "key_changed": published.key_changed}),
            ),
            Err(e) => {
                failed_repositories.push(name.clone());
                repositories.push(json!({"name": name, "status": "failed", "error_code": e.code, "error": orbit_redact::redact_credentials(&e.detail)}));
            }
        }
    }
    let mut refresh = None;
    let mut tools = Vec::new();
    for tool in &input.tools {
        let result = match &tool.repository {
            Some(repo) if failed_repositories.contains(&repo.name) => Err(ToolError::new(
                "tool.repository_failed",
                format!("repository {} did not publish", repo.name),
            )),
            _ => write_with(apt, Kind::Converge, tool, || {
                refresh.get_or_insert_with(|| apt.refresh(None)).clone()
            }),
        };
        tools.push(match result {
            Ok(mut value) => {
                value["id"] = json!(tool.id);
                value
            }
            Err(e) => json!({
                "id": tool.id, "package": tool.package, "manager": tool.manager,
                "status": "failed", "error_code": e.code, "error": orbit_redact::redact_credentials(&e.detail),
            }),
        });
    }
    for name in &input.removed_repositories {
        repositories.push(match apt.unpublish(name) {
            Ok(_) => json!({"name": name, "status": "removed"}),
            Err(e) => {
                json!({"name": name, "status": "failed", "error_code": e.code, "error": orbit_redact::redact_credentials(&e.detail)})
            }
        });
    }
    let changed = tools.iter().filter(|t| t["outcome"] == "applied").count();
    Ok(json!({"repositories": repositories, "tools": tools, "changed": changed}))
}

/// The Tool's constraint, checked.
fn constraint(input: &ToolInput) -> Result<Option<Constraint>, ToolError> {
    input
        .version_constraint
        .as_deref()
        .map(Constraint::parse)
        .transpose()
        .map_err(|e| ToolError::new("tool.constraint_invalid", e.to_string()))
}

/// Whether the apt version `raw` is inside `constraint` (any version is, without one).
fn allows(constraint: Option<&Constraint>, raw: &str) -> bool {
    constraint.is_none_or(|c| normalize_debian(raw).is_some_and(|v| c.allows(&v)))
}

/// Refuses an installed version outside the constraint; port of `verifyInstalled` in Orbit's `contract.ts`.
fn verify_installed(
    constraint: Option<&Constraint>,
    package: &str,
    raw: &str,
) -> Result<(), ToolError> {
    let Some(c) = constraint else {
        return Ok(());
    };
    let Some(version) = normalize_debian(raw) else {
        return Err(ToolError::new(
            "tool.installed_version_unparseable",
            format!("{package} {raw} cannot be compared with the constraint"),
        ));
    };
    if c.allows(&version) {
        Ok(())
    } else {
        Err(ToolError::new(
            "tool.installed_version_constraint_violated",
            format!("{package} {raw} is outside the constraint"),
        ))
    }
}

/// Whether a write must run, from the installed package; port of `before` in Orbit's `write.ts`.
fn needs_write(
    kind: Kind,
    input: &ToolInput,
    installed: Option<&orbit_host::Installed>,
    constraint: Option<&Constraint>,
) -> Result<bool, ToolError> {
    let package = &input.package;
    if let Some(found) = installed {
        // A present package that Orbit never installed or adopted is never taken over.
        if kind != Kind::Update && !input.package_owned {
            return Err(ToolError::new(
                "tool.package_already_installed",
                format!(
                    "{package} {} is installed and Orbit does not own it; adopt it first",
                    found.version
                ),
            ));
        }
    }
    if kind == Kind::Update {
        let Some(_) = installed else {
            return Err(ToolError::new(
                "tool.version_probe_failed",
                format!("{package} is not installed"),
            ));
        };
        if !input.package_owned {
            return Err(ToolError::new(
                "tool.state_invalid",
                format!("Orbit does not own {package}"),
            ));
        }
    }
    let Some(found) = installed else {
        return Ok(true);
    };
    // A held package at its desired version inside the constraint needs nothing; any other version needs a write apt refuses.
    if found.held {
        if input.switching_repository() {
            return Err(ToolError::new(
                "tool.package_held",
                format!("{package} is held at {}", found.version),
            ));
        }
        return match input.desired_version.as_deref() {
            None if allows(constraint, &found.version) => Ok(false),
            Some(desired) if desired == found.version && allows(constraint, &found.version) => {
                Ok(false)
            }
            _ => Err(ToolError::new(
                "tool.package_held",
                format!(
                    "{package} is held at {}; release it with apt-mark unhold",
                    found.version
                ),
            )),
        };
    }
    if input.switching_repository()
        || input
            .desired_version
            .as_deref()
            .is_some_and(|d| d != found.version)
    {
        return Ok(true);
    }
    verify_installed(constraint, package, &found.version)?;
    // Install and converge leave a present owned package; update asks apt for a new candidate.
    Ok(input.desired_version.is_none() && kind == Kind::Update)
}

/// Installs, updates or converges one Tool. `refresh` runs `apt-get update` first.
pub fn write<S: System>(
    apt: &Apt<'_, S>,
    kind: Kind,
    input: &ToolInput,
    refresh: bool,
) -> Result<Value, ToolError> {
    write_with(apt, kind, input, || {
        if refresh { apt.refresh(None) } else { Ok(()) }
    })
}

fn write_with<S: System>(
    apt: &Apt<'_, S>,
    kind: Kind,
    input: &ToolInput,
    refresh: impl FnOnce() -> Result<(), ToolError>,
) -> Result<Value, ToolError> {
    if input.manager != "apt" && input.version_constraint.is_some() {
        return Err(ToolError::new(
            "tool.constraint_invalid",
            "only an apt Tool takes a version_constraint",
        ));
    }
    if input.manager == "release" {
        return release::write(apt, kind, input);
    }
    input.validate()?;
    input.validate_processes(&apt.prefix)?;
    let package = &input.package;
    reserved::check(&apt.reserved, package)?;
    let constraint = constraint(input)?;
    let manager_version = apt.manager_version()?;
    let installed = apt.installed(package)?;
    let answer = |outcome: &str, version: Option<String>, held: bool| {
        json!({
            "package": package, "manager": "apt", "status": "installed", "outcome": outcome,
            "installed_version": version, "manager_version": manager_version, "held": held,
            "source": input.repository.as_ref().map_or("archive", |r| r.name.as_str()),
            "acquired": outcome == "applied",
        })
    };
    if !needs_write(kind, input, installed.as_ref(), constraint.as_ref())? {
        let found = installed.expect("a write is skipped only for an installed package");
        return Ok(answer("unchanged", Some(found.version), found.held));
    }
    let targets = process_targets(apt, input)?;
    let repository = input.repository.as_ref();
    let switching = input.switching_repository();
    let files = input
        .previous_repository
        .iter()
        .map(|old| &old.repository)
        .chain(repository)
        .map(|repo| SavedFile::read(apt.preferences_file(&repo.name)))
        .collect::<Result<Vec<_>, _>>()?;
    let write = || {
        if let Some(previous) = &input.previous_repository {
            let remaining = held_packages(&previous.packages, package, false);
            apt.pin(&previous.repository, &remaining)?;
        }
        if let Some(repository) = repository {
            apt.pin(
                repository,
                &held_packages(
                    &input.repository_packages,
                    package,
                    input.package_owned && !switching,
                ),
            )?;
        }
        refresh()?;
        let path = repository.map(|repo| apt.sources(&repo.name));
        let source = match path.as_deref() {
            Some(path) => AptCandidateSource::SourceList(path),
            None if switching => AptCandidateSource::AllIgnoringInstalled,
            None => AptCandidateSource::All,
        };
        let version = apt.candidate(package, input.desired_version.as_deref(), source)?;
        // Port of `candidate` in Orbit's `write_policy.ts`: apt's candidate is checked against the constraint, never chosen
        // from it. An update without an exact version stops at a candidate outside it; any other write is refused.
        if let Some(c) = &constraint {
            let normalized = normalize_debian(&version).ok_or_else(|| {
                ToolError::new(
                    "tool.candidate_version_unparseable",
                    format!("{package} {version} cannot be compared with the constraint"),
                )
            })?;
            if !c.allows(&normalized) {
                if kind == Kind::Update && input.desired_version.is_none() && !switching {
                    let found = installed.expect("an update needs an installed package");
                    return Ok(answer(
                        "blocked_by_constraint",
                        Some(found.version),
                        found.held,
                    ));
                }
                return Err(ToolError::new(
                    "tool.version_constraint_blocked",
                    format!("{package} {version}, apt's candidate, is outside the constraint"),
                ));
            }
        }
        let confirm_pin = || {
            if let Some(repository) = repository {
                apt.pin(
                    repository,
                    &confirmed_packages(&input.repository_packages, package),
                )?;
            }
            Ok(())
        };
        if let Some(found) = installed.as_ref().filter(|found| found.version == version) {
            if switching {
                confirm_pin()?;
            }
            return Ok(answer(
                if switching { "applied" } else { "unchanged" },
                Some(found.version.clone()),
                found.held,
            ));
        }
        let previous = installed.as_ref().map(|found| found.version.as_str());
        let after = apt
            .write(package, &version)
            .and_then(|()| apt.installed(package));
        let verified = after.and_then(|found| {
            found
                .filter(|found| found.version == version)
                .ok_or_else(|| {
                    ToolError::new(
                        "tool.installed_version_mismatch",
                        format!("{package} is not at {version} after the write"),
                    )
                })
        });
        let mut targets = targets;
        let found = match verified {
            Ok(found) => found,
            Err(error) => {
                return Err(revert_write(apt, input, previous, &mut targets, error));
            }
        };
        verify_processes(apt, input, &mut targets, || {
            revert_apt(apt, input, previous)
        })?;
        confirm_pin().map_err(|error| revert_write(apt, input, previous, &mut targets, error))?;
        Ok(answer("applied", Some(found.version), found.held))
    };
    write().map_err(|error| restore_files(&files, error))
}

/// A failed apt command or read may follow a partial write. Restore the version when it changed.
fn revert_write<S: System>(
    apt: &Apt<'_, S>,
    input: &ToolInput,
    previous: Option<&str>,
    targets: &mut [Box<dyn Checked + '_>],
    error: ToolError,
) -> ToolError {
    let Some(previous) = previous else {
        return error;
    };
    if apt
        .installed(&input.package)
        .is_ok_and(|found| found.is_some_and(|found| found.version == previous))
    {
        return error;
    }
    let restored = revert_apt(apt, input, Some(previous)).and_then(|()| {
        for target in targets {
            target.after_revert();
            check::check(target.as_mut(), apt.checks.wait(), apt.checks.timing())
                .map_err(|why| Revert::Failed(format!("on the previous version: {why}")))?;
        }
        Ok(())
    });
    match restored {
        Ok(()) => error,
        Err(cause) => error.with_failed_revert(cause),
    }
}

/// Installs the version that ran before an apt write, when the repository still offers it.
fn revert_apt<S: System>(
    apt: &Apt<'_, S>,
    input: &ToolInput,
    previous: Option<&str>,
) -> Result<(), Revert> {
    let package = &input.package;
    let Some(previous) = previous else {
        return Err(Revert::Unavailable(format!(
            "{package} had no version before this write"
        )));
    };
    let previous_repository = match &input.previous_repository {
        Some(previous) => {
            apt.pin(
                &previous.repository,
                &confirmed_packages(&previous.packages, package),
            )
            .map_err(|error| Revert::Failed(error.to_string()))?;
            Some(&previous.repository)
        }
        None if input.switching_repository() => None,
        None => input.repository.as_ref(),
    };
    if input.switching_repository()
        && let Some(repository) = &input.repository
    {
        apt.pin(
            repository,
            &held_packages(&input.repository_packages, package, false),
        )
        .map_err(|error| Revert::Failed(error.to_string()))?;
    }
    let path = previous_repository.map(|repo| apt.sources(&repo.name));
    let source = path
        .as_deref()
        .map_or(AptCandidateSource::All, AptCandidateSource::SourceList);
    let version = apt
        .candidate(package, Some(previous), source)
        .map_err(|e| match e.code {
            "tool.desired_version_unavailable" => {
                Revert::Unavailable(format!("{package}={previous} is no longer offered"))
            }
            _ => Revert::Failed(e.to_string()),
        })?;
    apt.write(package, &version)
        .map_err(|e| Revert::Failed(e.to_string()))?;
    match apt.installed(package) {
        Ok(Some(found)) if found.version == version => Ok(()),
        _ => Err(Revert::Failed(format!("{package} is not at {version}"))),
    }
}

/// Removes one Tool's package when Orbit owns it, then repins its repository's remaining owned packages. The agent Tool
/// is the core Tool and is never removed (`tool.core`).
pub fn remove<S: System>(apt: &Apt<'_, S>, input: &ToolInput) -> Result<Value, ToolError> {
    if agent_install::is_agent(input) {
        return Err(agent_install::core_refusal());
    }
    if input.manager == "release" {
        return release::remove(&apt.root, &apt.prefix, input);
    }
    input.validate()?;
    let package = &input.package;
    if input.package_owned {
        reserved::check(&apt.reserved, package)?;
    }
    let repin = || -> Result<(), ToolError> {
        if let Some(repository) = &input.repository {
            let remaining: Vec<String> = input
                .repository_packages
                .iter()
                .filter(|p| *p != package)
                .cloned()
                .collect();
            apt.pin(repository, &remaining)?;
        }
        Ok(())
    };
    if !input.package_owned {
        // A package Orbit never owned is never removed; only its repository preference changes.
        repin()?;
        return Ok(
            json!({"package": package, "manager": "apt", "status": "removed", "outcome": "record_only", "package_removed": false}),
        );
    }
    let outcome = match apt.installed(package)? {
        None => "unchanged",
        Some(found) if found.held => {
            return Err(ToolError::new(
                "tool.package_held",
                format!("{package} is held at {}", found.version),
            ));
        }
        Some(_) => {
            let plan = apt.removal_plan(package)?;
            if plan != [package.clone()] {
                return Err(ToolError::new(
                    "tool.removal_plan_unsafe",
                    format!("removing {package} would remove {}", plan.join(", ")),
                ));
            }
            if let Err(error) = apt.remove(package) {
                // dpkg can remove the package and still fail on another package's trigger: read it again.
                if apt.installed(package)?.is_some() {
                    return Err(error);
                }
            }
            "applied"
        }
    };
    repin()?;
    Ok(
        json!({"package": package, "manager": "apt", "status": "removed", "outcome": outcome, "package_removed": outcome == "applied"}),
    )
}

#[cfg(test)]
mod tests;

impl From<ToolError> for ActionError {
    fn from(error: ToolError) -> Self {
        Self::from_parts(error.to_string(), Some(error.code.into()), None)
    }
}
