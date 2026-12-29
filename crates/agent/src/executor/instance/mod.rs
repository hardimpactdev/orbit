//! The Instance actions.
//!
//! - `instance.create` and `instance.deploy`: whole actions whose phases ([`phases`]) run on the Instance's container
//!   ([`machine`]). A create makes the container, from the Instance image for the Project's default (its seed) or as a
//!   copy of the default's seed snapshot for every other Instance; checks out its branch through the node's mirror, writes
//!   its `.env`, runs the setup steps, installs and starts FrankenPHP and its Processes, and for a default takes the seed.
//!   A deploy brings a default to its branch's new commit and retakes the seed. A resent order continues where the last
//!   run stopped.
//!   Its `mail` phase sets up the container's mail path to the fleet's Mailpit ([`mail`], [`mail_target`]).
//! - `instance.mailpit_setup`: sets up or repairs the Instance's use of the fleet's Mailpit.
//! - `instance.destroy`: the container, the node's mirror of its repository and its sleep state.
//! - `conn.session_issue`, `conn.session_revoke`: held sessions of the Instance's Conn Server ([`conn`]).
//! - `instance.connection_environment`: an attached database's or websocket app's keys in `.env` and the container's
//!   path to its server ([`attach`]).
//! - `instance.sync_environment`: the stored `.env` values written into `.env`, every other line left as it is
//!   ([`environment`]).
//! - `instance.sleep`, `instance.wake`: hibernation (see [`power`]).
//! - `instance.transfer_export`, `instance.transfer_import`, `instance.transfer_restore`: moving the container to
//!   another node (see [`transfer`]).
//!
//! The Hub sends every value; the agent checks each one's shape and builds every command itself.

mod attach;
pub(crate) mod bootstrap;
pub(crate) mod build_jobs;
pub(super) mod check;
pub(crate) mod conn;
pub(super) mod dependencies;
pub(super) mod dev_env;
mod env;
mod environment;
pub(super) mod exec;
mod fleet;
pub(crate) mod github;
pub(super) mod incus;
pub(crate) use incus::running_since;
mod machine;
pub(super) mod mail;
pub(crate) mod nested;
pub(crate) mod peer;
mod phases;
pub(super) mod php_bridge;
mod phpactor;
pub(super) mod publish;
mod release;
pub(in crate::executor) use release::split;
mod replica;
pub(super) use replica::run as replicate;
#[cfg(test)]
pub(in crate::executor) use replica::{test_close, test_relay};
pub mod render;
mod source;
mod step_command;

use orbit_proto::{
    ActionError, MailTarget, action,
    phases::{self as timings, Phases, State as PhaseState},
};

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use orbit_host::{UnitEnsure, UnitState};
use orbit_incus::{
    InstanceRequest, InstanceState, SnapshotRequest, SnapshotSource, State, UnshiftSource,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::roles::{Settings, access, instances, runtime::Flavor};
use super::{Context, progress};
use incus::{exec, exec_in, push_file};
use orbit_incus::Session;

pub use attach::connection_environment;
#[cfg(test)]
pub(crate) use conn::test_container_status;
pub use conn::{session_issue, session_revoke};
pub use dev_env::dev_env;
pub use environment::sync_environment;
pub use machine::{setup, source_read};
pub use peer::{peer_client_identity, peer_trust_ensure};
use release::SHARED;
pub(super) use release::live_name;
pub use release::{
    Live, capacity_read, live, release_environment, release_read, rollback, split_web_deploy,
    split_worker_cutover, split_worker_prepare,
};
pub use source::project_source;
mod copy;
pub(super) mod mail_target;
mod power;
mod rebind;
mod rootfs;
mod transfer;
pub(super) use power::ensure_live_awake;
pub use power::{
    power_discard, power_forget, reconcile_stopped_defaults, restore_autostart_if_running,
    running_dev_containers, sleep, sleep_frozen, sleep_idle, sleep_idle_headless, wake,
    wake_on_visit, wake_socket,
};
pub use rootfs::log_root;
pub use transfer::{
    sweep_seed_archives, transfer_export, transfer_import, transfer_publish_conn, transfer_restore,
};

/// The workspace inside the container.
const WORKSPACE: &str = instances::WORKSPACE;
/// `agent`, the workspace's owner, and the group the app account shares the files with.
pub(crate) const AGENT_UID: u32 = 2750;
pub(crate) const APP_GID: u32 = 33;

pub(super) const FLAVOR: Flavor = Flavor::Development;

pub(crate) fn project(s: &Settings) -> String {
    instances::project(s, FLAVOR)
}

/// The node's Incus project for nested-fleet development Instances ([`instances::nested_project`]).
pub(crate) fn nested_project(s: &Settings) -> String {
    instances::nested_project(s)
}

/// The Incus project of development Instance `id`'s container: the node's nested project when the container is there
/// (a nested-fleet Instance), else the node's Instance project. A node that hosts no nested fleet asks nothing.
pub(crate) fn project_of(s: &Settings, id: u64) -> Result<String, String> {
    if instances::hosts_nested(s) {
        let nested = nested_project(s);
        if incus::exists(&nested, &container_name(id))? {
            return Ok(nested);
        }
    }
    Ok(project(s))
}

/// Whether a development container in the Incus project `project` may get the shared package cache: only one in the
/// node's shared Instance project ([`project`]), on a node that is not itself a container. The nested project's default
/// profile has no cache volume, which lives in the shared project, so a container there never prepares the cache or
/// gets its environment, whatever path reached it. Decided from the container's own project, as [`project_of`] resolves
/// it, never from what an order says.
pub(crate) fn shares_pkg_cache(s: &Settings, project: &str, node_in_container: bool) -> bool {
    !node_in_container && project == self::project(s)
}

/// Whether development container work in `project` exports the shared package cache: [`shares_pkg_cache`], and Incus and
/// the Instance pool can mount it ([`instances::dev_pkg_cache_supported`]). Asks Incus nothing for another project.
pub(crate) fn dev_pkg_cache(
    s: &Settings,
    client: &orbit_incus::Local,
    project: &str,
) -> Result<bool, String> {
    let node_in_container = instances::in_container();
    Ok(shares_pkg_cache(s, project, node_in_container)
        && instances::dev_pkg_cache_supported(
            client,
            node_in_container,
            &instances::pool(s, FLAVOR),
        )?)
}

/// Every Incus project a development Instance's container may be in on this node.
pub(crate) fn dev_projects(s: &Settings) -> Vec<String> {
    let mut all = vec![project(s)];
    if instances::hosts_nested(s) {
        all.push(nested_project(s));
    }
    all
}

/// Updates Conn in existing development Instances while holding each Instance's action lock.
/// Frozen Instances reconcile their files and live process on wake.
pub(super) fn sync_model_forwarding(ctx: &Context) -> Result<(), String> {
    // The shared project and, on a nested-fleet node, the nested one.
    for project in dev_projects(&ctx.roles) {
        sync_project_model_forwarding(ctx, &project)?;
    }
    Ok(())
}

fn dev_container_names(project: &str) -> Result<Vec<String>, String> {
    #[derive(Deserialize)]
    struct Container {
        name: String,
    }

    let list = orbit_incus::Local::default()
        .query_optional::<Vec<Container>>(
            &format!("/1.0/instances?project={project}&recursion=1"),
            Instant::now() + Duration::from_secs(30),
        )
        .map_err(incus::incus_error)?;
    Ok(list
        .into_iter()
        .flatten()
        .map(|container| container.name)
        .collect())
}

/// Reconciles each `instance-<id>` container in `names` under its Instance lock without advancing idle activity.
fn reconcile_dev_containers_with(
    maintenance: &mut instances::Maintenance,
    project: &str,
    names: &[String],
    nested: bool,
    mut status: impl FnMut(&str) -> Result<Option<String>, String>,
    mut reconcile: impl FnMut(u64, &str, &str) -> Result<(), String>,
    warning: &str,
) {
    for name in names {
        let Some(id) = name
            .strip_prefix("instance-")
            .and_then(|id| id.parse::<u64>().ok())
        else {
            continue;
        };
        let Some(_lock) = maintenance.hold(project, name, id) else {
            continue;
        };
        let update = (|| match status(name)?.as_deref() {
            Some(state @ "Running") => reconcile(id, name, state),
            Some(state @ "Stopped") if !nested => reconcile(id, name, state),
            _ => Ok(()),
        })();
        if let Err(error) = update {
            maintenance.skipped.insert(name.clone());
            tracing::warn!(instance = id, %error, "{warning}");
        }
    }
}

fn sync_project_model_forwarding(ctx: &Context, project: &str) -> Result<(), String> {
    let names = dev_container_names(project)?;
    reconcile_dev_containers_with(
        &mut instances::Maintenance::default(),
        project,
        &names,
        false,
        |name| Ok(incus::instance(project, name)?.map(|instance| instance.status)),
        |_id, name, state| match state {
            "Running" => rebind::sync_running_model_env(ctx, project, name),
            "Stopped" => rebind::sync_model_env(ctx, project, name).map(|_| ()),
            _ => Ok(()),
        },
        "Instance model configuration could not be reconciled",
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum RuntimeChange {
    // A provider was published but the rest of app-dev was not applied.
    ProvidersOnly,
    AppDev { cli_changed: bool },
}

/// After publishing the runtime, sync model files and Conn Server units without waking
/// frozen or stopped nested guests. Restart idle outdated Conn Servers and refresh
/// providers on other running guests. Busy Conn Servers wait for the background sweep.
/// Return whether to prune after releasing the role lock, plus deferred maintenance.
pub(super) fn reconcile_conn_after_runtime(
    ctx: &Context,
    s: &Settings,
    change: RuntimeChange,
    conn_server_changed: bool,
) -> Result<(bool, Vec<String>), String> {
    let available = super::roles::runtime::installed_agent_drivers(s);
    let mut prune = conn_server_changed;
    let mut problems = Vec::new();
    for project in dev_projects(s) {
        let names = match dev_container_names(&project) {
            Ok(names) => names,
            Err(error) => {
                tracing::warn!(%project, %error, "post-runtime Conn reconciliation failed");
                let dir = super::roles::deferred_maintenance(&s.address_problems())
                    .join("conn")
                    .join(&project);
                let problem = format!("{project}: conn.discovery_pending");
                orbit_atomic_file::publish_file_if_changed(
                    &dir.join("discovery"),
                    problem.as_bytes(),
                    0o600,
                )
                .map_err(|e| e.to_string())?;
                problems.push(problem);
                continue;
            }
        };
        let (restarted, busy) =
            reconcile_project_after_runtime(ctx, s, &project, &names, &available, change)?;
        prune |= restarted;
        problems.extend(busy);
    }
    Ok((prune, problems))
}

// An Instance's Conn work that a run could not finish stays recorded under one of these codes, and the next run does it
// again. The error itself may name a path or an address, so only the log has it.
/// The providers of its Conn Server were not read again.
const PROVIDER_REFRESH_PENDING: &str = "conn.provider_refresh_pending";
/// Its Conn Server cannot read its providers again before its deferred restart onto the node's release.
const RESTART_PENDING: &str = "conn.conn_server_restart_pending";
/// A step before the provider refresh failed.
const RECONCILE_FAILED: &str = "conn.reconcile_failed";

/// The code of a provider refresh that failed with `error` after its Conn Server's reconciliation ended in `outcome`.
fn refresh_problem(outcome: &conn::ConnServerReconcileOutcome, error: &str) -> &'static str {
    if matches!(outcome, conn::ConnServerReconcileOutcome::Deferred { .. })
        && orbit_agent::conn_guest::lacks_config_route(error)
    {
        RESTART_PENDING
    } else {
        PROVIDER_REFRESH_PENDING
    }
}

pub(super) fn reconcile_project_after_runtime(
    ctx: &Context,
    s: &Settings,
    project: &str,
    names: &[String],
    available: &[orbit_agent::conn_guest::Driver],
    change: RuntimeChange,
) -> Result<(bool, Vec<String>), String> {
    // Host and Conn work complete independently. Don't revisit a guest deferred
    // earlier in this run, even if its lifecycle order has since finished.
    let root = super::roles::deferred_maintenance(&s.address_problems());
    let conn_root = root.join("conn");
    let pending = instances::recorded_problems(&conn_root, project);
    let mut maintenance = instances::Maintenance::development();
    let host_busy = instances::recorded_problems(&root, project);
    for name in names {
        if let Some(problem) = host_busy.get(name) {
            maintenance.busy.insert(name.clone(), problem.clone());
        }
    }
    let nested = instances::hosts_nested(s) && project == nested_project(s);
    let mut any_conn_server_restarted = false;
    let mut problems = BTreeMap::new();
    reconcile_dev_containers_with(
        &mut maintenance,
        project,
        names,
        nested,
        |name| Ok(incus::instance(project, name)?.map(|instance| instance.status)),
        |id, name, state| match state {
            "Running" if change == RuntimeChange::ProvidersOnly => {
                conn::refresh_providers_if_needed(s, project, name, id, available, true)
                    .map(|_| ())
                    .inspect_err(|_| {
                        problems.insert(name.to_owned(), PROVIDER_REFRESH_PENDING);
                    })
            }
            "Stopped" if change == RuntimeChange::ProvidersOnly => Ok(()),
            "Running" => {
                let unit_migrated = conn::migrate_running_exec_start(s, project, name)?;
                // A model environment reload must not bypass the idle check
                // for a unit still running with the old process environment.
                let adopt_environment =
                    unit_migrated || conn::requires_environment_adoption(s, project, name)?;
                let model_restarted = if adopt_environment {
                    rebind::sync_model_env(ctx, project, name)?;
                    false
                } else {
                    rebind::sync_running_model_env_changed(ctx, project, name)?
                };
                let conn_server_outcome = conn::reconcile_running_conn_server(
                    s,
                    project,
                    name,
                    id,
                    unit_migrated && !model_restarted,
                );
                conn::record_conn_server_outcome(
                    &ctx.deferred_conn_servers,
                    project,
                    name,
                    conn_server_outcome.as_ref().map_err(String::as_str),
                    conn::container_run(project, name),
                );
                let outcome = conn_server_outcome?;
                let conn_server_restarted =
                    matches!(outcome, conn::ConnServerReconcileOutcome::Restarted { .. });
                any_conn_server_restarted |= conn_server_restarted;
                let force = change == RuntimeChange::AppDev { cli_changed: true }
                    || unit_migrated
                    || (adopt_environment && conn_server_restarted)
                    || pending.contains_key("discovery")
                    || pending.contains_key(name);
                if !matches!(outcome, conn::ConnServerReconcileOutcome::NotRunning)
                    && (force || !(model_restarted || conn_server_restarted))
                {
                    conn::refresh_providers_if_needed(s, project, name, id, available, force)
                        .inspect_err(|error| {
                            problems.insert(name.to_owned(), refresh_problem(&outcome, error));
                        })?;
                }
                Ok(())
            }
            "Stopped" => {
                ctx.deferred_conn_servers.forget(project, name);
                rebind::sync_model_env(ctx, project, name)?;
                let _ = conn::migrate_stopped_unit(s, project, name)?;
                Ok(())
            }
            _ => Ok(()),
        },
        "Instance Conn reconciliation after runtime failed",
    );
    for name in maintenance.busy.keys() {
        ctx.deferred_conn_servers.insert(project, name);
    }
    for name in &maintenance.skipped {
        let problem = problems.get(name).unwrap_or(&RECONCILE_FAILED);
        maintenance
            .busy
            .insert(name.clone(), format!("{project}/{name}: {problem}"));
    }
    maintenance.record(&conn_root, project)?;
    Ok((
        any_conn_server_restarted,
        maintenance.busy.into_values().collect(),
    ))
}

/// The node's bare mirror of an Instance's repository: Git fetches there, never in the container.
fn mirror(s: &Settings, id: u64) -> String {
    format!("{}/instance-repositories/{id}.git", s.lib())
}

fn parse<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, String> {
    serde_json::from_value(params.clone()).map_err(|e| format!("invalid params: {e}"))
}

/// `instance-<id>`, the container of Instance `id`.
pub(crate) fn container_name(id: u64) -> String {
    format!("instance-{id}")
}

/// A branch name Git accepts that cannot read as an option or a refspec (shared with the Hub
/// via [`orbit_proto::is_valid_branch`]).
fn valid_branch(b: &str) -> bool {
    orbit_proto::is_valid_branch(b)
}

/// A seed snapshot, `seed-<commit>`.
fn valid_seed(s: &str) -> bool {
    s.strip_prefix("seed-")
        .is_some_and(|c| (7..=64).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// An absolute path inside the workspace without `..`.
pub(super) fn in_workspace(p: &str) -> bool {
    (p == WORKSPACE || p.starts_with(&format!("{WORKSPACE}/")))
        && !p.split('/').any(|s| s == "..")
        && !p.contains(['\n', '\r', '\0'])
}

/// Runs `argv` in `dir` as `agent`, through `runuser` so it gets agent's groups.
fn as_agent(
    project: &str,
    name: &str,
    dir: &str,
    secs: u64,
    env: &[(&str, &str)],
    argv: &[&str],
) -> Result<String, String> {
    let mut environment = vec![("HOME", "/home/agent"), ("USER", "agent")];
    environment.extend_from_slice(env);
    let session = Session {
        cwd: Some(dir),
        environment: &environment,
        ..Session::default()
    };
    let mut full = vec!["runuser", "-u", "agent", "--"];
    full.extend_from_slice(argv);
    exec_in(project, name, secs, &session, &full)
}

/// A file of the container, or `None` when it does not exist.
fn pull_file(project: &str, name: &str, path: &str) -> Result<Option<String>, String> {
    Ok(incus::pull_file(project, name, path)?
        .map(|(bytes, _)| String::from_utf8_lossy(&bytes).into_owned()))
}

/// A `orbit-git` failure as an action error; its detail masks any credential.
fn git_error(failure: orbit_git::Failure) -> String {
    failure.to_string()
}

/// Git as `agent` inside the container.
fn git_at(project: &str, name: &str) -> Result<orbit_git::At, String> {
    orbit_git::At::new(project, name, "agent").map_err(git_error)
}

/// Whether an order is for a production Instance's release containers (`"flavor": "production"`).
fn production(params: &Value) -> bool {
    params.get("flavor").and_then(Value::as_str) == Some("production")
}

/// The Incus project of a development container whose order says whether it is `nested`.
fn development_project(s: &Settings, nested: bool) -> String {
    if nested {
        nested_project(s)
    } else {
        project(s)
    }
}

/// The egress owners an action leaves to refresh once it ends.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OwnerRefresh {
    /// None: the action changed no container, or already published its owner.
    Skip,
    /// The owner of the container `name` of `project` only.
    Instance { project: String, name: String },
    /// Every owner on the node.
    Full,
}

/// Which egress owners to refresh after action `kind` with `params`. A failed order counts too: it may have started or
/// removed a container.
pub(crate) fn owner_refresh(
    s: &Settings,
    kind: &str,
    params: &Value,
    succeeded: bool,
) -> OwnerRefresh {
    let nested = match kind {
        // A rollback, transfer, split or converge always refreshes every owner.
        action::INSTANCE_ROLLBACK
        | action::INSTANCE_TRANSFER_EXPORT
        | action::INSTANCE_TRANSFER_IMPORT
        | action::INSTANCE_TRANSFER_PUBLISH_CONN
        | action::INSTANCE_TRANSFER_RESTORE
        | action::INSTANCE_SPLIT_WORKER_PREPARE
        | action::INSTANCE_SPLIT_WEB_DEPLOY
        | action::INSTANCE_SPLIT_WORKER_CUTOVER
        | action::NODE_CONVERGE => return OwnerRefresh::Full,
        action::INSTANCE_CREATE | action::INSTANCE_DEPLOY | action::INSTANCE_DESTROY
            if production(params) =>
        {
            return OwnerRefresh::Full;
        }
        // A development create publishes its container's owner when it reads the address.
        action::INSTANCE_CREATE if succeeded => return OwnerRefresh::Skip,
        // Create and deploy carry the nested fleet itself, destroy only whether there is one.
        action::INSTANCE_CREATE | action::INSTANCE_DEPLOY => params["nested"].is_object(),
        action::INSTANCE_DESTROY => params["nested"].as_bool() == Some(true),
        _ => return OwnerRefresh::Skip,
    };
    // An order without a valid ID is refused before it touches a container.
    let Some(id) = params["instance_id"].as_u64() else {
        return OwnerRefresh::Skip;
    };
    OwnerRefresh::Instance {
        project: development_project(s, nested),
        name: container_name(id),
    }
}

/// `instance.create`: a development Instance's container ([`machine::create`]), or a production Instance's shared volume
/// and release folder ([`release::create`]).
pub fn create(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    if production(params) {
        release::create(ctx, params)
    } else {
        machine::create(ctx, params)
    }
}

/// `instance.deploy`: a development default's new commit and seed ([`machine::deploy`]), or a production release
/// ([`release::deploy`]).
pub fn deploy(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    if production(params) {
        release::deploy(ctx, params)
    } else {
        machine::deploy(ctx, params)
    }
}

// ---- instance.create ----

#[derive(Debug, Deserialize)]
struct Environment {
    content: String,
    #[serde(default)]
    merge: Option<env::Merge>,
}

#[derive(Debug, Deserialize)]
struct Source {
    instance_id: u64,
    snapshot: String,
    replica: Option<orbit_proto::replica::Verified>,
}

/// The `store` credential line of a GitHub App token for `url`'s host, as `orbit-git` takes it.
fn credential_line(url: &str, token: &str) -> Result<String, String> {
    if !orbit_proto::github_credentials::valid_token(token) {
        return Err("params: the GitHub token is not a GitHub token".into());
    }
    let host = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .filter(|h| !h.is_empty())
        .ok_or("params.repository_url must be an https URL")?;
    Ok(format!("https://x-access-token:{token}@{host}"))
}

/// The branch the origin's `HEAD` names, through `orbit-git`'s fetch path: the node's egress relay, and with a token
/// Git gets it through `orbit-git`'s askpass answers, only when the server asks, never in an argument; as the fetch.
fn remote_head(url: &str, token: Option<&str>) -> Result<String, String> {
    let line = token.map(|t| credential_line(url, t)).transpose()?;
    orbit_git::remote_head(
        &orbit_git::NodeSystem::new(),
        url,
        line.as_deref().map(str::as_bytes),
    )
    .map_err(git_error)?
    .filter(|b| valid_branch(b))
    .ok_or_else(|| "the origin names no default branch".into())
}

/// Fetches `branch` into the node's mirror, a bare repository made on the first fetch. Answers the commit, or `None` when
/// the origin has no such branch, which only a copy accepts.
/// With `token`, the GitHub App's token for the repository, which a private repository needs.
fn fetch(
    mirror: &str,
    url: &str,
    branch: &str,
    required: bool,
    token: Option<&str>,
) -> Result<Option<String>, String> {
    if let Some(parent) = Path::new(mirror).parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create mirror folder: {e}"))?;
    }
    let refname = format!("refs/heads/{branch}");
    let mut system = orbit_git::NodeSystem::new();
    let credential = token
        .map(|token| credential_line(url, token).map(|line| system.blob_of(line)))
        .transpose()?;
    let fetched = orbit_git::fetch(
        &system,
        &orbit_git::FetchInput::mirror(mirror, url, &refname, credential).map_err(git_error)?,
    )
    .map_err(git_error)?;
    match fetched.commit {
        None if required => Err(format!("the origin has no branch {branch}")),
        commit => Ok(commit),
    }
}

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const MAX_RELEASE_MEMORY_BYTES: u64 = 8 * GIB;
const MIN_RELEASE_MEMORY_BYTES: u64 = 512 * MIB;
const MAX_RELEASE_CPUS: usize = 4;
/// A nested-fleet container compiles the fleet it runs, so it may use more of the node than a standard one.
const MAX_NESTED_CPUS: usize = 8;

/// Orbit's development container settings: an isolated ID map, 4 CPUs, 8 GiB and 4,096 processes, for a create and a copy alike.
fn settings() -> std::collections::BTreeMap<String, String> {
    [
        ("limits.cpu", "4"),
        ("limits.memory", "8GiB"),
        ("limits.processes", "4096"),
        ("security.idmap.isolated", "true"),
    ]
    .into_iter()
    .map(|(key, value)| (key.into(), value.into()))
    .collect()
}

/// Computes production release container resource limits proportional to the host:
/// - `limits.memory`: `min(8 GiB, floor(host_mem_bytes * 75 / 100))` floored at `512 MiB` when host RAM is known,
///   falling back to `8GiB` only when host RAM detection is unavailable.
/// - `limits.cpu`: `min(4, host_cpus).max(1)` when host CPU count is known, falling back to `4` otherwise.
/// - `limits.processes`: `4096`.
pub(crate) fn release_settings_for_host(
    host_mem_bytes: Option<u64>,
    host_cpus: Option<usize>,
) -> std::collections::BTreeMap<String, String> {
    let memory = match host_mem_bytes {
        Some(bytes) => {
            let scaled = u64::try_from(u128::from(bytes) * 75 / 100).unwrap_or(u64::MAX);
            let capped_mib = scaled.clamp(MIN_RELEASE_MEMORY_BYTES, MAX_RELEASE_MEMORY_BYTES) / MIB;
            if capped_mib.is_multiple_of(1024) {
                format!("{}GiB", capped_mib / 1024)
            } else {
                format!("{capped_mib}MiB")
            }
        }
        None => "8GiB".to_owned(),
    };
    let cpu = match host_cpus {
        Some(cpus) => cpus.clamp(1, MAX_RELEASE_CPUS).to_string(),
        None => MAX_RELEASE_CPUS.to_string(),
    };
    [
        ("limits.cpu".to_owned(), cpu),
        ("limits.memory".to_owned(), memory),
        ("limits.processes".to_owned(), "4096".to_owned()),
    ]
    .into_iter()
    .collect()
}

fn parse_mem_total_bytes(meminfo: &str) -> Option<u64> {
    let kib: u64 = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|raw| raw.parse().ok())?;
    kib.checked_mul(1024).filter(|&bytes| bytes > 0)
}

fn host_mem_bytes() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_mem_total_bytes(&meminfo)
}

fn host_cpus() -> Option<usize> {
    std::thread::available_parallelism()
        .ok()
        .map(std::num::NonZeroUsize::get)
}

/// A nested-fleet container's `limits.cpu` on a node with `host_cpus`: `min(8, host_cpus).max(1)`.
pub(crate) fn nested_cpus(host_cpus: usize) -> String {
    host_cpus.clamp(1, MAX_NESTED_CPUS).to_string()
}

/// [`nested_cpus`] on this node.
///
/// # Errors
///
/// `instance.host_cpus_unreadable` when the node does not say how many CPUs it has.
pub(crate) fn host_nested_cpus() -> Result<String, String> {
    host_cpus().map(nested_cpus).ok_or_else(|| {
        "instance.host_cpus_unreadable: the node's CPU count is unavailable".to_owned()
    })
}

/// The resource limits that apply to every production release container of an Instance.
fn release_settings() -> std::collections::BTreeMap<String, String> {
    release_settings_for_host(host_mem_bytes(), host_cpus())
}

/// Makes the container from the Instance image in the flavor's project, with [`settings`] and `config`, and a 40 GiB root
/// disk where the pool can bound it (a btrfs pool takes no size).
fn create_from_image(
    s: &Settings,
    flavor: Flavor,
    name: &str,
    profiles: Option<Vec<String>>,
) -> Result<&'static str, String> {
    let pool = instances::pool(s, flavor);
    let role = match flavor {
        Flavor::Development => "app-dev",
        Flavor::Production => "app-prod",
    };
    let driver = orbit_incus::pool_read(&orbit_incus::PoolQuery {
        pool: pool.clone(),
        timeout_ms: 30_000,
        socket: None,
    })
    .map_err(|f| match f.code {
        "incus.pool_missing" => format!("pool {pool} not found: add the {role} role first"),
        _ => incus::incus_error(f),
    })?
    .driver;
    let config = match flavor {
        Flavor::Development => settings(),
        Flavor::Production => release_settings(),
    };
    let input = orbit_incus::CreateRequest {
        project: instances::project(s, flavor),
        name: name.into(),
        image: instances::image(s),
        timeout_seconds: 600,
        config,
        profiles,
        socket: None,
        root: (driver == "zfs").then(|| orbit_incus::RootDisk {
            pool,
            size: "40GiB".into(),
        }),
    };
    orbit_incus::instance_create(&input).map_err(incus::incus_error)?;
    Ok("image")
}

/// Copies the default's seed into the stopped container `name` of Instance `instance_id`: a clone on a ZFS or btrfs pool,
/// with the seed's own configuration and devices but its own NIC. The NIC names the copy's own ACL, made first and
/// allowing nothing, never the default's (Orbit's `--device eth0,security.acls=` on the copy). The copy gets its own
/// machine id and loses the seed's boot links before it starts ([`own_machine_id`], [`copy`]), and its first start
/// shifts its files back ([`start_container`]).
fn copy_seed(
    s: &Settings,
    target: &str,
    instance_id: u64,
    name: &str,
    from: &CopyFrom<'_>,
    inner: Option<nested::Own<'_>>,
    task: bool,
) -> Result<Option<nested::FreshTask>, String> {
    if target == from.project && name == from.instance {
        return Err(format!(
            "instance.default_seed_missing: {target}/{name} cannot be its own source"
        ));
    }
    let seed = incus::instance(from.project, from.instance)?.ok_or_else(|| {
        format!(
            "instance.default_seed_missing: {}/{} not found",
            from.project, from.instance
        )
    })?;
    if !seed.snapshots.iter().any(|s| s == from.snapshot) {
        return Err(format!(
            "instance.default_seed_moved: {} has no snapshot {}",
            from.instance, from.snapshot
        ));
    }
    attach::own_acl(s, instance_id, &BTreeSet::new())?;
    let order = copy_order(s, target, instance_id, name, from, inner);
    if task {
        return nested::FreshTask::copy(&order).map(Some);
    }
    orbit_incus::instance_ensure(&order).map_err(incus::incus_error)?;
    // instance_ensure already read the target back in its project and verified its state.
    Ok(None)
}

/// The snapshot a container is copied from: its default's seed, or a staged nested default's source pair in another
/// project of the node's Incus.
pub(super) struct CopyFrom<'a> {
    pub project: &'a str,
    pub instance: &'a str,
    pub snapshot: &'a str,
}

/// The copy's create in project `target` (the node's shared Instance project, or its nested project for a nested
/// Instance): the seed's snapshot with the copy's own NIC ([`copy_seed`]) and, for a nested-fleet copy, its own inner
/// volume, memory limit and CPU limit in place of its default's.
fn copy_order(
    s: &Settings,
    target: &str,
    instance_id: u64,
    name: &str,
    from: &CopyFrom<'_>,
    inner: Option<nested::Own<'_>>,
) -> InstanceRequest {
    let mut devices = std::collections::BTreeMap::from([(
        "eth0".into(),
        access::instance_nic(s, FLAVOR, instance_id),
    )]);
    let mut config = settings();
    if let Some(nested::Own { pool, memory, cpus }) = inner {
        config.insert("limits.memory".into(), memory);
        config.insert("limits.cpu".into(), cpus);
        devices.insert(
            orbit_proto::nested_fleet::DEVICE.into(),
            nested::device(pool, instance_id),
        );
    }
    InstanceRequest {
        project: target.into(),
        name: name.into(),
        timeout_seconds: 600,
        state: InstanceState::Stopped,
        profiles: Some(vec!["default".into()]),
        config: Some(config),
        devices: Some(devices),
        source: Some(SnapshotSource {
            project: from.project.into(),
            instance: from.instance.into(),
            snapshot: from.snapshot.into(),
        }),
        ..InstanceRequest::default()
    }
}

/// Writes a stopped copy's own machine id, from its Incus UUID, as Orbit's create writes it before the first start. The
/// same id each time, so a repeat changes nothing.
fn own_machine_id(project: &str, name: &str) -> Result<(), String> {
    let copied =
        incus::instance(project, name)?.ok_or_else(|| format!("the copy {name} is missing"))?;
    write_machine_id(project, name, &copied)
}

fn write_machine_id(project: &str, name: &str, copied: &incus::Present) -> Result<(), String> {
    let id = copied
        .config
        .get("volatile.uuid")
        .map(|u| u.replace('-', ""))
        .filter(|id| id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or_else(|| format!("the copy {name} has no Incus UUID"))?;
    push_file(
        project,
        name,
        "/etc/machine-id",
        0,
        0,
        "0444",
        format!("{id}\n").as_bytes(),
    )
}

/// Starts the container. A stopped container gets `systemd-networkd-wait-online.service` masked to `/dev/null` before
/// boot (covering cached images and seed snapshots made before the image mask, as Orbit's `instance.prepare` and
/// `instance-container-phase.yml` do). A copy of `unshift`'s seed first has its files shifted back by the seed's ID map
/// (Orbit's `unshift`): Incus copies them as they are on disk but drops the copy's record of the map, so the first start
/// would shift them again from the wrong base. A failed unshift deletes the copy, as in Orbit.
fn start_container(project: &str, name: &str, unshift: Option<(&str, &str)>) -> Result<(), String> {
    let stopped = incus::instance(project, name)?.is_some_and(|c| c.status != "Running");
    unshift_start(project, name, unshift, stopped)?;
    let t = Instant::now();
    wait_systemd(project, name)?;
    tracing::info!(
        container = name,
        systemd_ms = t.elapsed().as_millis(),
        "boot ready"
    );
    Ok(())
}

fn unshift_start(
    project: &str,
    name: &str,
    unshift: Option<(&str, &str)>,
    stopped: bool,
) -> Result<(), String> {
    let t = Instant::now();
    if stopped {
        incus::mask_wait_online(project, name)?;
    }
    let mask_ms = t.elapsed().as_millis();
    let ensure = Instant::now();
    let order = InstanceRequest {
        unshift: unshift.map(|(from, source)| UnshiftSource {
            project: from.into(),
            instance: source.into(),
        }),
        ..InstanceRequest::new(project, name, 120, InstanceState::Running)
            .map_err(incus::incus_error)?
    };
    if let Err(e) = orbit_incus::instance_ensure(&order).map_err(incus::incus_error) {
        if unshift.is_some() && e.starts_with("incus.idmap_unshift") {
            // A nested copy's inner volume comes off first: Incus refuses to delete a container that attaches one. It
            // comes off only a container confirmed stopped ([`nested::quiesce`]); otherwise the container and its volume
            // stay for the destroy. The volume stays for the next create, which copies it again, or for the destroy,
            // which removes it.
            let holds_inner = incus::read(project, name)
                .map(|c| c.is_some_and(|c| c.expanded_devices.contains_key(orbit_proto::nested_fleet::DEVICE)))
                .map_err(|r| format!("instance.clone_idmap_unshift_failed: {e}. Its devices are unknown, so it stays: {r}"))?;
            if holds_inner {
                match nested::quiesce(&mut nested::Running { project, name }, None) {
                    Ok(true) => {}
                    Ok(false) => return Err(format!("instance.clone_idmap_unshift_failed: {e}")),
                    Err(q) => {
                        return Err(format!(
                            "instance.clone_idmap_unshift_failed: {e}. {}",
                            q.message()
                        ));
                    }
                }
                orbit_incus::device_ensure(&orbit_incus::DeviceRequest {
                    project: project.into(),
                    instance: name.into(),
                    device: orbit_proto::nested_fleet::DEVICE.into(),
                    state: State::Absent,
                    timeout_ms: 60_000,
                    ..orbit_incus::DeviceRequest::default()
                })
                .map_err(|d| format!("instance.clone_idmap_unshift_failed: {e}. Its inner volume did not come off, so it stays: {}", incus::incus_error(d)))?;
            }
            let cleanup = InstanceRequest {
                project: project.into(),
                name: name.into(),
                state: InstanceState::Absent,
                force: true,
                timeout_seconds: 120,
                ..InstanceRequest::default()
            };
            let _ = orbit_incus::instance_ensure(&cleanup);
            return Err(format!("instance.clone_idmap_unshift_failed: {e}"));
        }
        return Err(e);
    }
    tracing::info!(
        container = name,
        mask_ms,
        ensure_ms = ensure.elapsed().as_millis(),
        "boot ensured"
    );
    Ok(())
}

/// Whether `systemctl is-system-running --wait` reported a booted systemd ready for unit control.
fn systemd_state_ready(output: &str) -> bool {
    matches!(output.trim(), "running" | "degraded")
}

/// Waits until the container's systemd has booted; `degraded` still counts as up. Right after a start its bus may not
/// exist yet, and `systemctl is-system-running --wait` then exits immediately with `offline` or a bus connect error:
/// retry until it reports `running` or `degraded`, or the 90-second deadline expires.
fn wait_systemd(project: &str, name: &str) -> Result<(), String> {
    wait_systemd_with(name, SYSTEMD_WAIT, || {
        incus::exec_status(
            project,
            name,
            SYSTEMD_WAIT.as_secs(),
            &["systemctl", "is-system-running", "--wait"],
        )
        .map(|done| system_state(&done.stdout, &done.stderr))
    })
}

/// How long [`wait_systemd`] waits for a container's systemd, and each `systemctl is-system-running --wait` at most.
const SYSTEMD_WAIT: Duration = Duration::from_secs(90);

/// What `systemctl is-system-running` reported: its standard output, then its standard error (a bus connect error has
/// no state). Its exit code is not used: `degraded` exits non-zero yet counts as up.
fn system_state(stdout: &[u8], stderr: &[u8]) -> String {
    let mut state = String::from_utf8_lossy(stdout).into_owned();
    state.push_str(&String::from_utf8_lossy(stderr));
    state
}

/// [`wait_systemd`]'s loop: `read` answers one state, or an error when the command could not run. Retries every 50 ms
/// until the state is ready or `limit` has passed, then names the last state or error.
fn wait_systemd_with(
    name: &str,
    limit: Duration,
    mut read: impl FnMut() -> Result<String, String>,
) -> Result<(), String> {
    let deadline = Instant::now() + limit;
    let secs = limit.as_secs();
    loop {
        match read() {
            Ok(state) if systemd_state_ready(&state) => return Ok(()),
            Ok(state) if Instant::now() >= deadline => {
                return Err(format!(
                    "systemd in {name} did not come up within {secs}s ({})",
                    state.trim()
                ));
            }
            Err(e) if Instant::now() >= deadline => {
                return Err(format!(
                    "systemd in {name} did not come up within {secs}s: {e}"
                ));
            }
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// The container's IPv4 address on eth0, once DHCP gave it one.
fn address(project: &str, name: &str) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(addr) = incus::address(project, name)? {
            return Ok(addr);
        }
        if Instant::now() >= deadline {
            return Err(format!("container {name} got no IPv4 address within 60s"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Reserves `ip` on the development container's `eth0` ([`incus::pin_address`]), as a release's is: the Hub records
/// this address as the container's site upstream. Refuses with `instance.address_changed` when `eth0` already reserves
/// another.
fn pin_address(project: &str, name: &str, ip: &str) -> Result<(), String> {
    match incus::pin_address(None, project, name, ip)? {
        None => Ok(()),
        Some(other) => Err(format!(
            "instance.address_changed: container {name} reserves {other}, not {ip}"
        )),
    }
}

/// The branch a fresh workspace's `HEAD` names until the checkout; no Instance branch is valid under this name.
const UNBORN: &str = "orbit/unborn";

/// Where a first checkout's branch starts: the origin's commit of `from`, which is the branch itself or, for a branch the
/// origin lacks, the create's base branch.
#[derive(Debug, PartialEq, Eq)]
struct Start {
    from: String,
    commit: String,
}

/// The first checkout's [`Start`]: `fetched`, the origin's commit of `branch`, or else, when `base` names another branch,
/// the origin's commit of `base` that `fetch` brings into the mirror. `None` when the origin has neither, such as an empty
/// repository; only a copy gets this far without the branch, and it starts the branch at its seed's commit.
fn checkout_start(
    branch: &str,
    fetched: Option<String>,
    base: Option<&str>,
    fetch: impl FnOnce(&str) -> Result<Option<String>, String>,
) -> Result<Option<Start>, String> {
    if let Some(commit) = fetched {
        return Ok(Some(Start {
            from: branch.to_owned(),
            commit,
        }));
    }
    let Some(base) = base.filter(|b| *b != branch) else {
        return Ok(None);
    };
    Ok(fetch(base)?.map(|commit| Start {
        from: base.to_owned(),
        commit,
    }))
}

/// Brings the branch into the workspace through a bundle from the mirror: `start.from` fetched into
/// `refs/remotes/origin/<from>` and the branch checked out at `start.commit` with `orbit-git` as `agent`. The default's
/// workspace starts empty; a copy's holds the seed's checkout and moves to its own branch, at the origin's commit of the
/// branch or, when the origin lacks it, of the base branch; or at the seed's commit when the origin has neither. A local
/// base branch is left as the seed holds it. Returns the commit.
fn checkout(
    project: &str,
    name: &str,
    mirror: &str,
    branch: &str,
    start: Option<&Start>,
    fresh: bool,
) -> Result<String, String> {
    let system = orbit_git::NodeSystem::new();
    let at = git_at(project, name)?;
    // A fresh workspace starts on an unborn placeholder branch: `orbit-git` makes the real branch at its commit and refuses
    // a `HEAD` that already names the wanted branch without one. The placeholder never holds a commit, so it leaves no ref.
    if fresh {
        orbit_git::init_worktree(&system, WORKSPACE, UNBORN, &at).map_err(git_error)?;
    }
    let order = match start {
        Some(start) => bring_start(
            &system,
            mirror,
            WORKSPACE,
            Some(at),
            branch,
            start,
            &format!("/tmp/{name}-{}.bundle", std::process::id()),
            "/tmp/workspace.bundle",
            |made, into| {
                incus::push_node_file(project, name, made, into, (AGENT_UID, AGENT_UID, "0600"))
            },
            |into| incus::remove_file(project, name, into),
        )?,
        None => {
            let Some(head) =
                orbit_git::head_commit(&system, WORKSPACE, Some(&at)).map_err(git_error)?
            else {
                return Err("the seed's workspace has no commit".into());
            };
            orbit_git::CheckoutInput::on_branch(WORKSPACE, branch, Some(at))
                .and_then(|input| input.starting_at(&head))
                .map_err(git_error)?
        }
    };
    let done = orbit_git::checkout(&system, &order).map_err(git_error)?;
    match (done.branch.as_deref(), done.head) {
        (Some(on), Some(head)) if on == branch => Ok(head),
        (on, head) => Err(format!(
            "the workspace is at {head:?} on {on:?}, not on {branch}"
        )),
    }
}

/// Bundles `start.from` out of `mirror` into the host file `made`, which `push` copies to `into` where Git in `worktree`
/// reads it; fetches it into `refs/remotes/origin/<from>` and checks it brought `start.commit`. Both bundle files are
/// removed on every path. Answers the order that puts `branch` at `start.commit`, made from that ref when missing.
#[expect(
    clippy::too_many_arguments,
    reason = "The container transport is passed in so the Git path runs the same on the host"
)]
fn bring_start(
    system: &orbit_git::NodeSystem,
    mirror: &str,
    worktree: &str,
    at: Option<orbit_git::At>,
    branch: &str,
    start: &Start,
    made: &str,
    into: &str,
    push: impl FnOnce(&str, &str) -> Result<(), String>,
    remove: impl FnOnce(&str) -> Result<(), String>,
) -> Result<orbit_git::CheckoutInput, String> {
    let refname = format!("refs/heads/{}", start.from);
    let remote = format!("refs/remotes/origin/{}", start.from);
    let bundled = orbit_git::bundle_ensure(
        system,
        &orbit_git::BundleInput::new(mirror, &refname, made).map_err(git_error)?,
    )
    .map_err(git_error);
    let pushed = bundled.and_then(|_| push(made, into));
    let _ = std::fs::remove_file(made);
    pushed?;
    let fetched = orbit_git::FetchInput::bundle(worktree, into, &refname, &remote, at.clone())
        .map_err(git_error)
        .and_then(|input| orbit_git::fetch(system, &input).map_err(git_error));
    remove(into)?;
    if fetched?.commit.as_deref() != Some(start.commit.as_str()) {
        return Err(format!("the bundle did not bring {}", start.commit));
    }
    orbit_git::CheckoutInput::on_branch(worktree, branch, at)
        .and_then(|input| input.starting_at(&remote))
        .and_then(|input| input.resetting_to(&start.commit))
        .map_err(git_error)
}

/// Records which Instance the workspace was checked out for and at which commit (Orbit's `workspace-checkout` mark).
fn mark_checkout(
    s: &Settings,
    project: &str,
    name: &str,
    id: u64,
    commit: &str,
) -> Result<(), String> {
    let mark = json!({"instance_id": id, "commit": commit}).to_string() + "\n";
    push_file(
        project,
        name,
        &format!("/var/lib/{}/workspace-checkout", s.prefix),
        0,
        0,
        "0600",
        mark.as_bytes(),
    )
}

/// The `.git/info/exclude` line of a workspace path, with Git's pattern characters escaped.
fn exclude_line(relative: &str) -> String {
    let mut line = String::from("/");
    for c in relative.chars() {
        if "\\*?[".contains(c) {
            line.push('\\');
        }
        line.push(c);
    }
    line
}

/// Writes `.env`: the file already there (a copy's from its seed), else the checkout's `.env.example`, merged with the
/// Hub's render (Orbit's merge: the keys the Instance owns from the render, dropped and credential keys removed, the
/// default's hosts rewritten); and keeps `.env` out of Git. Answers the merge's key names, never a value.
fn write_env(
    project: &str,
    name: &str,
    app: &str,
    rendered: &Environment,
    fresh: bool,
) -> Result<Value, String> {
    let path = format!("{app}/.env");
    let base = match pull_file(project, name, &path)? {
        Some(existing) => existing,
        None if fresh => {
            pull_file(project, name, &format!("{app}/.env.example"))?.unwrap_or_default()
        }
        None => String::new(),
    };
    let (merged, keys) = env::merge(&base, &rendered.content, rendered.merge.as_ref());
    push_file(
        project,
        name,
        &path,
        AGENT_UID,
        APP_GID,
        "0640",
        merged.as_bytes(),
    )?;
    let exclude = format!("{WORKSPACE}/.git/info/exclude");
    let held = pull_file(project, name, &exclude)?.unwrap_or_default();
    let rel = path
        .strip_prefix(&format!("{WORKSPACE}/"))
        .unwrap_or(".env");
    let entry = exclude_line(rel);
    if !held.lines().any(|l| l.trim() == entry) {
        let mut next = held;
        if !next.is_empty() && !next.ends_with('\n') {
            next.push('\n');
        }
        next.push_str(&entry);
        next.push('\n');
        push_file(
            project,
            name,
            &exclude,
            AGENT_UID,
            AGENT_UID,
            "0644",
            next.as_bytes(),
        )?;
    }
    serde_json::to_value(keys).map_err(|e| e.to_string())
}

/// The bridge's own address, the one the node's Caddy reaches containers from.
fn bridge_gateway(s: &Settings) -> Result<String, String> {
    let bridge = instances::bridge(s);
    incus::bridge_address(&bridge)?.ok_or_else(|| format!("bridge {bridge} has no IPv4 address"))
}

/// The runtime container `name` runs, as its Incus configuration records it ([`instances::Runtime::of`]).
pub(crate) fn runtime(project: &str, name: &str) -> Result<instances::Runtime, String> {
    let present =
        incus::instance(project, name)?.ok_or_else(|| format!("container {name} not found"))?;
    Ok(instances::Runtime::of(&present.config))
}

/// The runtime development container `name` runs and the development variables it gets, both as its own Incus
/// configuration records them.
fn recorded_environment(
    s: &Settings,
    project: &str,
    name: &str,
) -> Result<(instances::Runtime, instances::Toolset), String> {
    let present =
        incus::instance(project, name)?.ok_or_else(|| format!("container {name} not found"))?;
    let root = super::roles::runtime::root(s);
    Ok((
        instances::Runtime::of(&present.config),
        instances::Toolset::of(&root, FLAVOR, &present.config),
    ))
}

/// Refuses a selection with a minor that is not pinned or that the node does not serve yet: the Hub converges the
/// node's runtimes before it sends an Instance a new minor.
fn check_selection(s: &Settings, selection: &instances::Selection) -> Result<(), ActionError> {
    selection.validate().map_err(|(field, message)| {
        ActionError::coded(format!("params.runtime.{field}"), message)
    })?;
    let root = super::roles::runtime::root(s);
    let php_minor = selection
        .php
        .as_deref()
        .unwrap_or(orbit_proto::runtimes::php().default);
    let served = [
        super::roles::runtime::shared_bin(&root),
        super::roles::runtime::php_bin(&root, php_minor),
    ]
    .into_iter()
    .chain(
        selection
            .bun
            .iter()
            .map(|m| super::roles::runtime::bun_bin(&root, m)),
    )
    .find(|dir| !Path::new(dir).is_dir());
    match served {
        Some(dir) => Err(ActionError::from(format!(
            "instance.runtime_unavailable: the node does not serve {dir} yet"
        ))
        .with_code("instance.runtime_unavailable")),
        None => Ok(()),
    }
}

/// Returns whether config changed and whether the container was running.
fn record_selection_config(
    s: &Settings,
    project: &str,
    name: &str,
    selection: &instances::Selection,
) -> Result<(bool, bool), ActionError> {
    check_selection(s, selection)?;
    let present =
        incus::instance(project, name)?.ok_or_else(|| format!("container {name} not found"))?;
    let changed = orbit_incus::config_ensure(&orbit_incus::ConfigRequest {
        socket: None,
        project: project.into(),
        instance: name.into(),
        config: instances::selection_config(s, selection),
        timeout_ms: 60_000,
    })
    .map_err(incus::incus_error)?
        > 0;
    Ok((changed, present.status == "Running"))
}

/// Records `selection` on container `name`: its Incus configuration, which names the minors and gives every Incus
/// session and lifecycle step their `PATH`, and its runtime environment files for systemd units and login shells. A
/// running container's systemd reloads when its environment changed. Answers whether anything changed.
pub(crate) fn record_selection(
    s: &Settings,
    flavor: Flavor,
    project: &str,
    name: &str,
    selection: &instances::Selection,
) -> Result<bool, ActionError> {
    let (changed, running) = record_selection_config(s, project, name, selection)?;
    let published = publish_selection(s, flavor, project, name, selection, running)?;
    Ok(changed || published)
}

fn publish_selection(
    s: &Settings,
    flavor: Flavor,
    project: &str,
    name: &str,
    selection: &instances::Selection,
    running: bool,
) -> Result<bool, ActionError> {
    let mut changed = false;
    let gateway = bridge_gateway(s)?;
    let pkg_cache =
        flavor == Flavor::Development && dev_pkg_cache(s, &orbit_incus::Local::default(), project)?;
    let toolset = match flavor {
        Flavor::Development => recorded_environment(s, project, name)?.1,
        Flavor::Production => instances::Toolset::Production,
    };
    let mut systemd = false;
    for (path, content) in instances::node_bound_files(
        s,
        &instances::Runtime::Selected(selection.clone()),
        &super::roles::egress::origin(&gateway),
        pkg_cache,
        toolset,
    ) {
        if incus::push_file_changed(project, name, &path, 0, 0, "0644", content.as_bytes())? {
            changed = true;
            systemd |= path.contains("/systemd/system.conf.d/");
        }
    }
    if systemd && running {
        incus::exec(project, name, 30, &["systemctl", "daemon-reload"])?;
    }
    Ok(changed)
}

/// Shell script that waits up to 30s until EVERY listed systemd unit is active (`systemctl is-active` with multiple
/// arguments returns 0 if ANY one unit is active, so each unit must be checked individually).
const WAIT_ACTIVE_SCRIPT: &str = r#"
for i in $(seq 1 600); do
    all=1
    for u in "$@"; do
        if ! systemctl is-active --quiet -- "$u"; then
            all=0
            break
        fi
    done
    if [ "$all" -eq 1 ]; then
        exit 0
    fi
    sleep 0.05
done
for u in "$@"; do
    if ! systemctl is-active --quiet -- "$u"; then
        printf '%s did not become active within 30s\n' "$u" >&2
        exit 1
    fi
done
"#;

fn wait_active(project: &str, name: &str, units: &[String]) -> Result<(), String> {
    if units.is_empty() {
        return Ok(());
    }
    let mut argv = vec!["sh", "-c", WAIT_ACTIVE_SCRIPT, "sh"];
    argv.extend(units.iter().map(String::as_str));
    exec(project, name, 45, &argv).map(drop)
}

/// One snapshot of the container, `present` or `absent`.
fn snapshot(project: &str, name: &str, snapshot: &str, state: State) -> Result<u32, String> {
    orbit_incus::snapshot_ensure(&SnapshotRequest {
        project: project.into(),
        instance: name.into(),
        name: snapshot.into(),
        state,
        timeout_ms: 300_000,
        stateful: (state == State::Present).then_some(false),
        ..SnapshotRequest::default()
    })
    .map_err(incus::incus_error)
}

/// The container's mail path to `smtp`.
fn mail_proxy(
    s: &Settings,
    project: &str,
    name: &str,
    id: u64,
    smtp: MailTarget,
) -> Result<Value, ActionError> {
    mail::proxy(
        project,
        name,
        &mail::Target {
            prefix: &s.prefix,
            smtp,
            state: &s.state,
            instance_id: id,
        },
    )
}

/// Projects the mailer after the proxy is ready. Returns the receipt and whether the file changed.
fn project_mailer(
    project: &str,
    name: &str,
    application: &str,
    setting: mail::Mail,
    proxy: &Value,
) -> Result<(Value, bool), ActionError> {
    match (setting, proxy["status"].as_str()) {
        (_, Some("skipped")) => Ok((Value::Null, false)),
        (mail::Mail::Project, _) => Ok((json!({"status": "left_to_project"}), false)),
        (mail::Mail::Mailpit, _) => mail::apply_mailer(project, name, application),
    }
}

// ---- instance.mailpit_setup ----

#[derive(Debug, Deserialize)]
struct MailpitSetupParams {
    instance_id: u64,
    /// The application folder, which holds `.env`.
    application: String,
    /// The Project's mail setting.
    mail: mail::Mail,
    /// The active `mail-dev` holder's SMTP listener; absent while the fleet has none.
    #[serde(default)]
    mail_target: Option<MailTarget>,
}

/// Sets up or repairs one Instance's use of the fleet's Mailpit, as Orbit's `instance:mail:update` did for the node's:
/// the container's mail proxies are in place and reach it, and with `mail: mailpit` the stock mailer line points at it. A
/// changed `.env` clears Laravel's cached configuration and restarts the Instance's running units. A stopped container is
/// refused, not started. Without a Mailpit to use the proxy is skipped (`no_fleet_mailpit`) and `.env` stays as written.
/// Answers `{mailpit, proxy, mailer, restarted}`, where `mailpit` is the target's `{address, port}`, with the `unit` and
/// its `state` on a node that still runs its own.
pub fn mailpit_setup(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let p: MailpitSetupParams = parse(params)?;
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    let effective = ctx.roles.effective();
    let s = &effective;
    let project = project_of(s, p.instance_id)?;
    let name = container_name(p.instance_id);
    let container = incus::instance(&project, &name)?.ok_or_else(|| {
        ActionError::coded(
            "instance.host_unavailable",
            format_args!("container {name} not found"),
        )
    })?;
    if container.status != "Running" {
        return Err(ActionError::coded(
            "process.target_inactive",
            format_args!("container {name} is not running"),
        ));
    }
    let choice = mail_target::choose(s, p.mail_target)?;
    let mailpit = match choice {
        mail_target::Choice::Nothing => Value::Null,
        mail_target::Choice::Fleet(target) => json!(target),
        mail_target::Choice::Own(target) => {
            let unit = super::roles::mailpit::own_unit(s);
            let started = orbit_host::unit_ensure(
                &orbit_host::NodeSystem::new(),
                &UnitEnsure {
                    unit: unit.clone(),
                    enabled: true,
                    state: UnitState::Running,
                    budget_ms: 60_000,
                },
            )
            .map_err(incus::host_error)?
            .changed();
            json!({
                "address": target.address,
                "port": target.port,
                "unit": unit,
                "state": if started { "started" } else { "running" },
            })
        }
    };
    let proxy = mail_target::connect(s, &project, &name, p.instance_id, choice)?;
    let (mailer, changed) = project_mailer(&project, &name, &p.application, p.mail, &proxy)?;
    let restarted = if changed {
        attach::refresh(s, &project, &name, &p.application)?
    } else {
        Vec::new()
    };
    Ok(json!({
        "mailpit": mailpit,
        "proxy": proxy,
        "mailer": mailer,
        "restarted": restarted,
    }))
}

// ---- instance.destroy ----

#[derive(Debug, Deserialize)]
struct DestroyParams {
    instance_id: u64,
    /// Required when the destroy runs teardown steps.
    application: Option<String>,
    /// The Project's teardown steps, run in order before the container goes. Their commands are secrets.
    #[serde(default)]
    teardown_steps: Vec<TeardownStep>,
    /// A nested-fleet Instance: its inner volume `inner-<id>` goes with the container.
    #[serde(default)]
    nested: bool,
    /// The Project's nested fleet, whose inner guests stop before the container does ([`nested::quiesce`]).
    #[serde(default)]
    fleet: Option<orbit_proto::nested_fleet::NestedFleet>,
}

/// One teardown step, as the Hub sends it.
#[derive(Debug, Deserialize)]
struct TeardownStep {
    name: String,
    command: String,
    timeout_seconds: u64,
}

/// A teardown step failure as Orbit codes it: exit 124 is the step's deadline, 127 a command the container lacks.
fn teardown_error(step: &str, error: &phases::StepFailure) -> ActionError {
    match error.exit_code() {
        Some(124) => ActionError::coded(
            "command.deadline_exceeded",
            format_args!("teardown step {step} ran past its timeout"),
        ),
        Some(127) => ActionError::coded(
            "instance.teardown_step_unavailable",
            format_args!("teardown step {step}: {error}"),
        ),
        _ => ActionError::coded(
            "instance.teardown_step_failed",
            format_args!("teardown step {step} failed: {error}"),
        ),
    }
}

/// Runs one teardown step through `run` and reports its phase `teardown:<name>`: `running`, then `done` or `failed`, so a
/// failed step never stays `running`. Answers its seconds.
fn teardown_step(
    phases: &Phases,
    step: &TeardownStep,
    run: impl FnOnce() -> Result<(), phases::StepFailure>,
) -> Result<f64, ActionError> {
    let phase = format!("teardown:{}", step.name);
    progress::report(&phase, "running", None, None);
    let t = Instant::now();
    let ran = run();
    let elapsed = t.elapsed();
    let state = if ran.is_ok() {
        PhaseState::Done
    } else {
        PhaseState::Failed
    };
    phases.record(&phase, state, elapsed);
    let seconds = timings::seconds(timings::millis(elapsed));
    progress::report(&phase, state.as_str(), Some(seconds), None);
    ran.map_err(|e| teardown_error(&step.name, &e))?;
    Ok(seconds)
}

fn check_teardown(steps: &[TeardownStep]) -> Result<(), String> {
    for step in steps {
        let name_ok = (1..=63).contains(&step.name.len())
            && step
                .name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
        if !name_ok
            || !(1..=orbit_proto::step_limits::MAX_TIMEOUT_SECONDS).contains(&step.timeout_seconds)
            || step.command.is_empty()
        {
            return Err("params.teardown_steps: a step is not valid".into());
        }
    }
    Ok(())
}

/// Runs the teardown steps in the application folder as `agent`, in order, after waking a sleeping or stopped
/// container through the power path. A container whose workspace was never checked
/// out for this Instance runs none. Answers each step's seconds.
fn teardown(
    ctx: &Context,
    project: &str,
    name: &str,
    p: &DestroyParams,
    phases: &Phases,
) -> Result<Value, ActionError> {
    if p.teardown_steps.is_empty() {
        return Ok(json!([]));
    }
    let application = p
        .application
        .as_deref()
        .filter(|dir| in_workspace(dir))
        .ok_or_else(|| {
            ActionError::coded(
                "params.application",
                "must be inside the workspace for teardown",
            )
        })?;
    let id = p.instance_id;
    phases.run("awake", || power::ensure_awake(ctx, id, None))?;
    let mark = phases.run("checkout", || {
        pull_file(
            project,
            name,
            &format!("/var/lib/{}/workspace-checkout", ctx.roles.prefix),
        )
    })?;
    let checked_out = mark
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .is_some_and(|m| m["instance_id"].as_u64() == Some(id));
    if !checked_out {
        return Ok(json!([]));
    }
    let command = step_command::StepCommand {
        id,
        instance_name: None,
        application,
        dev_env: None,
        pkg_cache: false,
        // The container goes next.
        log: None,
    };
    let mut report = Vec::new();
    for step in &p.teardown_steps {
        let seconds = teardown_step(phases, step, || {
            command.run(project, name, step.timeout_seconds, &step.command)
        })?;
        report.push(json!({"name": step.name, "seconds": seconds}));
    }
    Ok(Value::Array(report))
}

/// Runs the teardown steps, then deletes the container with its snapshots and the node's mirror. Answers
/// `{container, removed, teardown, phases}`; a container that is already gone counts as removed. A failed teardown step
/// stops the removal, so the Instance stays for a rerun.
pub fn destroy(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let phases = Phases::default();
    let result = if production(params) {
        release::destroy(ctx, params, &phases)
    } else {
        destroy_development(ctx, params, &phases)
    };
    with_phases(result, &phases, params["instance_id"].as_u64(), "destroy")
}

/// Answers `result` with what its phases took. An error carries none, so they are logged with its code; never its
/// text, which can hold a command's output.
fn with_phases(
    mut result: Result<Value, ActionError>,
    phases: &Phases,
    instance_id: Option<u64>,
    action: &str,
) -> Result<Value, ActionError> {
    match &mut result {
        Ok(answer) => answer["phases"] = phases.to_value(),
        Err(error) => tracing::info!(
            instance_id,
            action,
            code = error.code(),
            phases = %phases.to_value(),
            "instance action failed"
        ),
    }
    result
}

fn destroy_development(
    ctx: &Context,
    params: &Value,
    phases: &Phases,
) -> Result<Value, ActionError> {
    let p: DestroyParams = parse(params)?;
    check_teardown(&p.teardown_steps)?;
    // Before anything is removed, and without waiting for the Hub: whoever still holds the credential loses it now.
    if let Ok(id) = i64::try_from(p.instance_id) {
        ctx.model_access.evict(id);
    }
    let s = &ctx.roles;
    // A nested-fleet Instance's container and inner volume are in the nested project, also after a create that failed
    // before its container was there.
    let project = development_project(s, p.nested);
    let id = p.instance_id;
    let name = container_name(id);
    let existed = phases.run("presence", || incus::exists(&project, &name))?;
    let torn_down = if existed {
        teardown(ctx, &project, &name, &p, phases)?
    } else {
        json!([])
    };
    let inner = p.nested.then(|| nested::Inner {
        project: project.clone(),
        pool: instances::pool(s, FLAVOR),
        id: p.instance_id,
    });
    // The inner volume comes off first: Incus refuses to delete a container whose devices attach a custom volume. It
    // comes off only a container confirmed stopped, its inner guests first; anything else fails closed, attached.
    if existed && let Some(inner) = &inner {
        let there = phases.run("quiesce", || {
            nested::quiesce(
                &mut nested::Running {
                    project: &project,
                    name: &name,
                },
                p.fleet.as_ref(),
            )
        })?;
        if there {
            phases.run("detach", || inner.detach(&name))?;
        }
    }
    let removal = if existed {
        Some(InstanceRequest {
            force: true,
            ..InstanceRequest::new(&project, &name, 300, InstanceState::Absent)
                .map_err(incus::incus_error)?
        })
    } else {
        None
    };
    let inner_removed =
        remove_development(s, p.instance_id, removal, inner.as_ref(), None, phases)?;
    forget_development(ctx, p.instance_id, &project, &name, phases)?;
    Ok(json!({
        "container": name,
        "removed": existed,
        "inner_removed": inner_removed,
        "teardown": torn_down,
    }))
}

// Called under the original lifecycle lock, after any inner volume has been safely detached.
fn remove_development(
    s: &Settings,
    id: u64,
    removal: Option<InstanceRequest>,
    inner: Option<&nested::Inner>,
    socket: Option<&str>,
    phases: &Phases,
) -> Result<Option<bool>, ActionError> {
    if let Some(mut order) = removal {
        order.socket = socket.into();
        phases
            .run("container", || orbit_incus::instance_ensure(&order))
            .map_err(incus::incus_error)?;
    }
    // The servers the Instance attached go with its container: its own ACL is no longer in use.
    let acl = orbit_incus::AclRequest {
        socket: socket.map(str::to_owned),
        project: "default".into(),
        name: access::instance_acl(s, id),
        state: State::Absent,
        timeout_ms: 60_000,
        ..orbit_incus::AclRequest::default()
    };
    phases
        .run("acl", || orbit_incus::acl_ensure(&acl))
        .map_err(incus::incus_error)?;
    inner
        .map(|i| phases.run("volume", || i.remove_at(socket)))
        .transpose()
}

fn forget_development(
    ctx: &Context,
    id: u64,
    project: &str,
    name: &str,
    phases: &Phases,
) -> Result<(), ActionError> {
    let s = &ctx.roles;
    let mirror = mirror(s, id);
    phases.run("mirror", || {
        match std::fs::remove_dir_all(&mirror) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove mirror: {e}")),
        }
        let _ = std::fs::remove_file(machine::checkout_lock_path(s, id));
        Ok(())
    })?;
    // A slept Instance's plan, limits record, asleep marker and access logs go with its container, and so does its mail
    // record.
    phases.run("power", || power_forget(ctx, id))?;
    phases
        .run("mail", || mail::forget(&s.state, id))
        .map_err(|e| format!("remove mail state: {e}"))?;
    phases.time("transfer_conn", || {
        transfer::forget_import_state(&s.state, id);
        // The Instance no longer runs a Conn Server to report or sweep.
        ctx.deferred_conn_servers.forget(project, name);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn only_the_shared_project_on_a_real_node_shares_the_package_cache() {
        let s = crate::executor::tests::ctx().roles;
        assert!(shares_pkg_cache(&s, &project(&s), false));
        assert!(!shares_pkg_cache(&s, &project(&s), true));
        for other in [
            nested_project(&s),
            instances::project(&s, Flavor::Production),
        ] {
            assert!(!shares_pkg_cache(&s, &other, false), "{other}");
        }
        // Record selection, rebind and setup steps ask Incus nothing for a nested container: an unreachable Incus
        // still answers that it gets no cache environment.
        let dead = tempfile::tempdir().unwrap();
        let dead = orbit_incus::Local::at(dead.path().join("none.sock").to_str().unwrap());
        assert_eq!(dev_pkg_cache(&s, &dead, &nested_project(&s)), Ok(false));
    }

    #[test]
    fn a_development_order_refreshes_only_its_own_egress_owner() {
        let s = crate::executor::tests::ctx().roles;
        let one = |project: &str| OwnerRefresh::Instance {
            project: project.into(),
            name: "instance-7".into(),
        };
        let (plain, nested) = (one(&project(&s)), one(&nested_project(&s)));
        assert_ne!(plain, nested);
        let fleet = json!({"instance_id": 7, "nested": {}});
        let flagged = json!({"instance_id": 7, "nested": true});
        for params in [json!({"instance_id": 7}), fleet.clone()] {
            let done = owner_refresh(&s, action::INSTANCE_CREATE, &params, true);
            assert_eq!(done, OwnerRefresh::Skip);
        }
        for (kind, succeeded, nested_params) in [
            (action::INSTANCE_CREATE, false, &fleet),
            (action::INSTANCE_DEPLOY, true, &fleet),
            (action::INSTANCE_DEPLOY, false, &fleet),
            (action::INSTANCE_DESTROY, true, &flagged),
            (action::INSTANCE_DESTROY, false, &flagged),
        ] {
            for params in [
                json!({"instance_id": 7}),
                json!({"instance_id": 7, "nested": null, "flavor": "development"}),
                json!({"instance_id": 7, "nested": false}),
            ] {
                assert_eq!(owner_refresh(&s, kind, &params, succeeded), plain, "{kind}");
            }
            let got = owner_refresh(&s, kind, nested_params, succeeded);
            assert_eq!(got, nested, "{kind}");
        }
        // An order refused for its ID touched no container.
        for kind in [
            action::INSTANCE_CREATE,
            action::INSTANCE_DEPLOY,
            action::INSTANCE_DESTROY,
        ] {
            for params in [
                json!({}),
                json!({"instance_id": "7"}),
                json!({"instance_id": -7}),
            ] {
                let got = owner_refresh(&s, kind, &params, false);
                assert_eq!(got, OwnerRefresh::Skip, "{kind}");
            }
        }
        assert_eq!(
            owner_refresh(&s, action::PING, &json!({"instance_id": 7}), true),
            OwnerRefresh::Skip
        );
    }

    #[test]
    fn an_order_for_several_containers_refreshes_every_egress_owner() {
        let s = crate::executor::tests::ctx().roles;
        let production = json!({"instance_id": 7, "flavor": "production"});
        let development = json!({"instance_id": 7});
        for (kind, params) in [
            (action::INSTANCE_CREATE, &production),
            (action::INSTANCE_DEPLOY, &production),
            (action::INSTANCE_DESTROY, &production),
            (action::INSTANCE_ROLLBACK, &development),
            (action::INSTANCE_TRANSFER_EXPORT, &development),
            (action::INSTANCE_TRANSFER_IMPORT, &development),
            (action::INSTANCE_TRANSFER_PUBLISH_CONN, &development),
            (action::INSTANCE_TRANSFER_RESTORE, &development),
            (action::INSTANCE_SPLIT_WORKER_PREPARE, &development),
            (action::INSTANCE_SPLIT_WEB_DEPLOY, &development),
            (action::INSTANCE_SPLIT_WORKER_CUTOVER, &development),
            (action::NODE_CONVERGE, &json!({})),
        ] {
            for succeeded in [true, false] {
                let got = owner_refresh(&s, kind, params, succeeded);
                assert_eq!(got, OwnerRefresh::Full, "{kind}");
            }
        }
    }

    /// A first checkout's start: the origin's own branch when it has it, else a distinct base branch's fresh head.
    #[test]
    fn a_branch_the_origin_lacks_starts_at_the_base_branch() {
        let c = |n: char| n.to_string().repeat(40);
        let never = |b: &str| -> Result<Option<String>, String> { panic!("fetched {b}") };
        // The origin has the branch: it is checked out as before and the base is never fetched.
        assert_eq!(
            checkout_start("task-7", Some(c('a')), Some("main"), never).unwrap(),
            Some(Start {
                from: "task-7".into(),
                commit: c('a')
            })
        );
        // A new task instance's branch: the base branch is fetched and the branch starts at its head.
        let mut asked = Vec::new();
        let start = checkout_start("task-7", None, Some("main"), |b| {
            asked.push(b.to_owned());
            Ok(Some(c('b')))
        });
        assert_eq!(
            start.unwrap(),
            Some(Start {
                from: "main".into(),
                commit: c('b')
            })
        );
        assert_eq!(asked, ["main"]);
        // No base, the base is the branch itself, or the origin lacks the base too (an empty repository): the seed's commit.
        assert_eq!(checkout_start("task-7", None, None, never).unwrap(), None);
        assert_eq!(
            checkout_start("main", None, Some("main"), never).unwrap(),
            None
        );
        assert_eq!(
            checkout_start("task-7", None, Some("main"), |_| Ok(None)).unwrap(),
            None
        );
        // A failed base fetch fails the checkout rather than falling back to a stale seed.
        assert_eq!(
            checkout_start("task-7", None, Some("main"), |_| Err("offline".into())).unwrap_err(),
            "offline"
        );
    }

    fn git(at: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("/usr/bin/git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .arg("-C")
            .arg(at)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn commit(at: &Path, file: &str, text: &str) -> String {
        std::fs::write(at.join(file), text).unwrap();
        git(at, &["add", file]);
        git(at, &["commit", "--quiet", "-m", text]);
        git(at, &["rev-parse", "HEAD"])
    }

    /// An origin whose `main` moved on after a seed's workspace was cloned at `seed`, and the node's mirror of it.
    struct Moved {
        dir: tempfile::TempDir,
        seed: String,
        main: String,
        task: String,
    }

    impl Moved {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let origin = dir.path().join("origin");
            std::fs::create_dir(&origin).unwrap();
            git(&origin, &["init", "--quiet", "-b", "main"]);
            let seed = commit(&origin, "app.txt", "seed\n");
            git(dir.path(), &["clone", "--quiet", "origin", "workspace"]);
            let main = commit(&origin, "app.txt", "fresh\n");
            git(&origin, &["checkout", "--quiet", "-b", "pushed", &seed]);
            let task = commit(&origin, "task.txt", "pushed\n");
            git(&origin, &["checkout", "--quiet", "main"]);
            git(
                dir.path(),
                &["clone", "--quiet", "--mirror", "origin", "mirror.git"],
            );
            Self {
                dir,
                seed,
                main,
                task,
            }
        }

        fn path(&self, name: &str) -> String {
            self.dir.path().join(name).display().to_string()
        }

        fn workspace(&self) -> PathBuf {
            self.dir.path().join("workspace")
        }

        /// Runs [`bring_start`] and its checkout on the host, with a plain copy as the transport; answers the branch and commit.
        fn check_out(&self, branch: &str, start: &Start) -> Result<(String, String), String> {
            let system = orbit_git::NodeSystem::new();
            let into = self.path("workspace.bundle");
            let order = bring_start(
                &system,
                &self.path("mirror.git"),
                &self.path("workspace"),
                None,
                branch,
                start,
                &self.path("made.bundle"),
                &into,
                |made, into| {
                    std::fs::copy(made, into)
                        .map(drop)
                        .map_err(|e| e.to_string())
                },
                |into| std::fs::remove_file(into).map_err(|e| e.to_string()),
            )?;
            assert!(!Path::new(&self.path("made.bundle")).exists());
            assert!(!Path::new(&into).exists());
            let done = orbit_git::checkout(&system, &order).map_err(git_error)?;
            Ok((done.branch.unwrap(), done.head.unwrap()))
        }

        fn rev(&self, name: &str) -> String {
            git(&self.workspace(), &["rev-parse", name])
        }
    }

    #[test]
    fn a_new_branch_starts_at_the_fetched_base_head_not_the_seed() {
        let o = Moved::new();
        assert_ne!(o.seed, o.main);
        let start = Start {
            from: "main".into(),
            commit: o.main.clone(),
        };
        assert_eq!(
            o.check_out("task-7", &start).unwrap(),
            ("task-7".to_owned(), o.main.clone())
        );
        assert_eq!(o.rev("refs/remotes/origin/main"), o.main);
        // The seed's local base branch is left as the seed holds it.
        assert_eq!(o.rev("refs/heads/main"), o.seed);
        assert_eq!(
            std::fs::read_to_string(o.workspace().join("app.txt")).unwrap(),
            "fresh\n"
        );
        // A retry after a partial checkout lands on the same commit.
        assert_eq!(
            o.check_out("task-7", &start).unwrap(),
            ("task-7".to_owned(), o.main.clone())
        );
    }

    #[test]
    fn a_base_branch_as_long_as_a_branch_name_allows_starts_the_new_branch() {
        // `refs/remotes/origin/<base>` is longer than 255 bytes: only the base's own name is bounded.
        let one = "b".repeat(241);
        let two = format!("{}/{}", "a".repeat(120), "c".repeat(120));
        for base in [one, two] {
            assert!(valid_branch(&base));
            let o = Moved::new();
            git(
                &o.dir.path().join("mirror.git"),
                &["update-ref", &format!("refs/heads/{base}"), &o.main],
            );
            let start = Start {
                from: base.clone(),
                commit: o.main.clone(),
            };
            assert_eq!(
                o.check_out("task-7", &start).unwrap(),
                ("task-7".to_owned(), o.main.clone())
            );
            assert_eq!(o.rev(&format!("refs/remotes/origin/{base}")), o.main);
        }
    }

    #[test]
    fn a_branch_the_origin_has_is_checked_out_at_its_own_head() {
        let o = Moved::new();
        let start = Start {
            from: "pushed".into(),
            commit: o.task.clone(),
        };
        assert_eq!(
            o.check_out("pushed", &start).unwrap(),
            ("pushed".to_owned(), o.task.clone())
        );
        assert_eq!(o.rev("refs/remotes/origin/pushed"), o.task);
        // The base branch is neither fetched nor moved.
        assert_eq!(o.rev("refs/remotes/origin/main"), o.seed);
        assert_eq!(o.rev("refs/heads/main"), o.seed);
    }

    #[test]
    fn the_base_branch_itself_is_checked_out_at_its_fresh_head() {
        let o = Moved::new();
        let start = Start {
            from: "main".into(),
            commit: o.main.clone(),
        };
        assert_eq!(
            o.check_out("main", &start).unwrap(),
            ("main".to_owned(), o.main.clone())
        );
        assert_eq!(o.rev("refs/remotes/origin/main"), o.main);
    }

    #[test]
    fn a_bundle_without_the_expected_commit_is_refused_before_the_checkout() {
        let o = Moved::new();
        let start = Start {
            from: "main".into(),
            commit: o.seed.clone(),
        };
        let err = o.check_out("task-7", &start).unwrap_err();
        assert_eq!(err, format!("the bundle did not bring {}", o.seed));
        assert_eq!(git(&o.workspace(), &["branch", "--show-current"]), "main");
    }

    #[test]
    fn destroy_order_accepts_additive_teardown_fields() {
        let order: DestroyParams = parse(&json!({
            "instance_id": 3,
            "teardown_steps": [
                {"name": "cleanup", "command": "true", "timeout_seconds": 30, "extra": true},
            ],
        }))
        .unwrap();
        check_teardown(&order.teardown_steps).unwrap();
    }

    /// A feature copy's NIC names its own ACL, never its default's: the seed's NIC carries what the default attached.
    #[test]
    fn a_seed_copy_takes_its_own_nic() {
        let s = &crate::executor::tests::ctx().roles;
        let from = CopyFrom {
            project: "orbit-dev",
            instance: "instance-3",
            snapshot: "seed-c1",
        };
        let order = copy_order(s, &project(s), 9, "instance-9", &from, None);
        assert_eq!(
            order.project,
            project(s),
            "a plain copy stays in the shared project"
        );
        let config = order.config.as_ref().expect("the copy's limits");
        assert_eq!(config["limits.cpu"], "4", "a standard container");
        assert_eq!(config["limits.memory"], "8GiB");
        assert_eq!(build_jobs::from_config(config), Ok(2));
        let devices = order.devices.expect("seed devices");
        assert!(!devices.contains_key("inner-pool"));
        let nic = &devices["eth0"];
        assert_eq!(
            nic["security.acls"],
            format!("{}-instances,{}", s.prefix, access::instance_acl(s, 9))
        );
        assert_eq!(nic["security.acls.default.egress.action"], "reject");
        assert_eq!(nic["network"], instances::bridge(s));
        // Not the default's reserved address: the copy's create reserves the one the bridge gives it.
        assert!(nic.get("ipv4.address").is_none(), "{nic:?}");
        assert_eq!(order.source.expect("seed source").instance, "instance-3");
    }

    /// A nested copy names its own inner volume, never its default's.
    #[test]
    fn a_nested_seed_copy_takes_its_own_inner_volume() {
        let s = &crate::executor::tests::ctx().roles;
        let from = CopyFrom {
            project: "orbit-instances-nested",
            instance: "orbit-base",
            snapshot: "base-20261212-0800-abc",
        };
        for (host, cpus) in [(16, "8"), (6, "6"), (4, "4")] {
            let order = copy_order(
                s,
                &nested_project(s),
                9,
                "instance-9",
                &from,
                Some(nested::Own {
                    pool: "orbit-instances",
                    memory: "32GiB".into(),
                    cpus: nested_cpus(host),
                }),
            );
            let config = order.config.expect("the copy's limits");
            assert_eq!(config["limits.cpu"], cpus, "{host}");
            assert_eq!(config["limits.memory"], "32GiB");
        }
        let order = copy_order(
            s,
            &nested_project(s),
            9,
            "instance-9",
            &from,
            Some(nested::Own {
                pool: "orbit-instances",
                memory: "32GiB".into(),
                cpus: nested_cpus(16),
            }),
        );
        let source = order.source.clone().expect("source");
        assert_eq!(source.project, "orbit-instances-nested");
        assert_eq!(
            order.project,
            nested_project(s),
            "the copy lands in the node's own nested project, not the source's or the shared one"
        );
        assert_ne!(order.project, project(s));
        let inner = &order.devices.expect("seed devices")["inner-pool"];
        assert_eq!(inner["source"], "inner-9");
        assert_eq!(inner["pool"], "orbit-instances");
        assert_eq!(inner["path"], "/srv/inner-pool");
    }

    #[test]
    fn mailpit_setup_needs_the_setting_and_a_workspace_application() {
        let err = parse::<MailpitSetupParams>(
            &json!({"instance_id": 1, "application": "/srv/workspace"}),
        )
        .unwrap_err();
        assert!(err.contains("mail"), "{err}");
        let ctx = crate::executor::tests::ctx();
        let err = mailpit_setup(
            &ctx,
            &json!({"instance_id": 1, "application": "/etc", "mail": "mailpit"}),
        )
        .unwrap_err();
        assert!(err.message().contains("inside the workspace"), "{err}");
    }

    #[test]
    fn a_github_token_becomes_a_store_line_for_the_url_host_only() {
        assert_eq!(
            credential_line("https://github.com/acme/shop.git", "ghs_abc").unwrap(),
            "https://x-access-token:ghs_abc@github.com"
        );
        assert!(credential_line("https://github.com/acme/shop.git", "a b").is_err());
        assert!(credential_line("ssh://github.com/acme/shop", "ghs_abc").is_err());
        let env = orbit_git::askpass_env(
            credential_line("https://github.com/acme/shop", "ghs_abc")
                .unwrap()
                .as_bytes(),
            "https://github.com/acme/shop",
        )
        .unwrap();
        assert!(env.contains(&(
            "Password for 'https://x-access-token@github.com': ".into(),
            "ghs_abc".into()
        )));
        // A token never goes to another host.
        assert!(
            orbit_git::askpass_env(
                b"https://x-access-token:ghs_abc@github.com",
                "https://evil.test/acme/shop"
            )
            .is_err()
        );
    }

    #[test]
    fn shapes() {
        for ok in [
            "main",
            "feature/x-1",
            "release/2.0+lts",
            "dependabot/npm_and_yarn/@types/node-20",
            "fix/#123",
            "feature/café",
        ] {
            assert!(valid_branch(ok), "{ok}");
        }
        for bad in [
            "", "HEAD", "@", "-x", "a..b", "a b", "x.lock", "x.LOCK", "a.lock/b", "a/.b", "a@{1}",
            "/a", "a/", "a~1", "a^1", "a:b", "a?b", "a*b", "a[b", "a\\b",
        ] {
            assert!(!valid_branch(bad), "{bad}");
        }
        assert!(!valid_branch(&"b".repeat(256)));
        assert!(valid_seed("seed-0123abc"));
        assert!(!valid_seed("seed-xyz1234"));
        assert!(!valid_seed("next-0123abc"));
        assert!(in_workspace("/srv/workspace/apps/web"));
        assert!(!in_workspace("/srv/workspace/../etc"));
        assert!(!in_workspace("/srv/workspaces"));
        assert_eq!(container_name(7), "instance-7");
        assert_eq!(exclude_line(".env"), "/.env");
        assert_eq!(exclude_line("apps/[x]/.env"), "/apps/\\[x]/.env");
    }

    #[test]
    fn the_placeholder_branch_is_never_an_instance_branch_name_git_would_hold() {
        // Valid for Git, so `git init` takes it; it cannot be asked for as an Instance branch that is also unborn there.
        assert!(valid_branch(UNBORN));
        assert_ne!(UNBORN, "main");
    }

    /// A failed action answers its own error and logs what its phases took, never the error's text.
    #[test]
    fn a_failed_action_logs_its_phases_and_keeps_its_error() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(log.reopen().unwrap()))
            .finish();
        let phases = Phases::default();
        phases
            .run("power_sleep", || Err::<(), _>("broke"))
            .unwrap_err();
        let failed = Err(ActionError::coded(
            "instance.sleep_failed",
            "output with synthetic-secret",
        ));
        let result = tracing::subscriber::with_default(subscriber, || {
            with_phases(failed, &phases, Some(7), "sleep")
        });
        assert_eq!(result.unwrap_err().code(), "instance.sleep_failed");
        let logged = std::fs::read_to_string(log.path()).unwrap();
        for part in [
            "instance.sleep_failed",
            "power_sleep",
            "\"state\":\"failed\"",
        ] {
            assert!(logged.contains(part), "{part}: {logged}");
        }
        assert!(!logged.contains("synthetic-secret"), "{logged}");
    }

    /// A teardown step that fails reports `failed` before the action ends, so its phase never stays `running`.
    #[test]
    fn a_failed_teardown_step_reports_failed() {
        use std::sync::{Arc, Mutex};
        let step = TeardownStep {
            name: "drop".into(),
            command: "false".into(),
            timeout_seconds: 30,
        };
        let phases = Phases::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let err = {
            let seen = Arc::clone(&seen);
            let _scope = progress::scope(
                "op.0",
                Box::new(move |p| seen.lock().expect("seen").push((p.phase, p.state))),
            );
            teardown_step(&phases, &step, || {
                Err(phases::StepFailure::Exit { code: 1, log: None })
            })
            .unwrap_err()
        };
        assert_eq!(phases.to_value()["teardown:drop"]["state"], "failed");
        assert_eq!(err.code(), "instance.teardown_step_failed");
        let seen = seen.lock().expect("seen");
        assert_eq!(
            seen.as_slice(),
            [
                ("teardown:drop".to_owned(), "running".to_owned()),
                ("teardown:drop".to_owned(), "failed".to_owned()),
            ]
        );
    }

    #[test]
    fn teardown_failures_carry_orbits_codes() {
        for (status, code) in [
            (124, "command.deadline_exceeded"),
            (127, "instance.teardown_step_unavailable"),
            (1, "instance.teardown_step_failed"),
        ] {
            assert_eq!(
                teardown_error(
                    "a",
                    &phases::StepFailure::Exit {
                        code: status,
                        log: None,
                    },
                )
                .code(),
                code
            );
        }
        let p: DestroyParams = parse(&json!({"instance_id": 1, "teardown_steps": [
            {"name": "drop", "command": "true", "timeout_seconds": 30}]}))
        .unwrap();
        assert!(check_teardown(&p.teardown_steps).is_ok());
        let p: DestroyParams = parse(&json!({"instance_id": 1, "teardown_steps": [
            {"name": "Drop", "command": "true", "timeout_seconds": 30}]}))
        .unwrap();
        assert!(check_teardown(&p.teardown_steps).is_err());
        assert!(
            parse::<DestroyParams>(&json!({"instance_id": 1}))
                .unwrap()
                .teardown_steps
                .is_empty()
        );
    }

    #[test]
    fn systemd_state_ready_accepts_only_running_or_degraded() {
        assert!(systemd_state_ready("running\n"));
        assert!(systemd_state_ready("degraded\n"));
        assert!(!systemd_state_ready("offline\n"));
        assert!(!systemd_state_ready("initializing\n"));
        assert!(!systemd_state_ready("starting\n"));
        assert!(!systemd_state_ready(
            "Failed to connect to system scope bus via local transport: No such file or directory\n"
        ));
        assert!(!systemd_state_ready(""));
    }

    #[test]
    fn system_state_keeps_a_non_zero_degraded_and_a_bus_error() {
        // The exit code is not an input: `degraded` exits 1 and still counts as up.
        assert!(systemd_state_ready(&system_state(b"degraded\n", b"")));
        assert!(systemd_state_ready(&system_state(b"running\n", b"")));
        // A bus that does not exist yet answers only on standard error, and is not up.
        let bus = system_state(
            b"",
            b"Failed to connect to bus: No such file or directory\n",
        );
        assert!(bus.contains("Failed to connect to bus"), "{bus}");
        assert!(!systemd_state_ready(&bus));
    }

    #[test]
    fn wait_systemd_retries_until_ready_and_names_the_last_state_or_failure() {
        let mut answers = vec![
            Err("systemctl: incus.exec_failed".to_owned()),
            Ok("offline".to_owned()),
            Ok("starting\n".to_owned()),
            Ok("degraded\n".to_owned()),
        ]
        .into_iter();
        let mut reads = 0;
        let waited = wait_systemd_with("instance-7", Duration::from_secs(60), || {
            reads += 1;
            answers.next().expect("no read after a ready state")
        });
        assert_eq!(waited, Ok(()));
        assert_eq!(reads, 4);

        // At the deadline, the last state or process failure is the error.
        let stuck = wait_systemd_with("instance-7", Duration::ZERO, || Ok("offline\n".to_owned()));
        assert_eq!(
            stuck,
            Err("systemd in instance-7 did not come up within 0s (offline)".to_owned())
        );
        let failed = wait_systemd_with("instance-7", Duration::ZERO, || {
            Err("systemctl did not finish within 90s".to_owned())
        });
        assert_eq!(
            failed,
            Err("systemd in instance-7 did not come up within 0s: systemctl did not finish within 90s".to_owned())
        );
    }

    #[test]
    fn wait_active_script_requires_all_units_to_be_active() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_systemctl = bin.join("systemctl");
        // Emulates real `systemctl is-active`: returns 0 if ANY passed unit is `a.service`, non-zero if ONLY `b.service`.
        std::fs::write(
            &fake_systemctl,
            "#!/bin/sh\nfor arg in \"$@\"; do [ \"$arg\" = \"a.service\" ] && exit 0; done\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();

        let short_script = WAIT_ACTIVE_SCRIPT
            .replace("seq 1 600", "seq 1 2")
            .replace("0.05", "0.01");
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );

        // Single active unit succeeds.
        let ok = std::process::Command::new("sh")
            .args(["-c", &short_script, "sh", "a.service"])
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(
            ok.status.success(),
            "{}",
            String::from_utf8_lossy(&ok.stderr)
        );

        // Active + inactive unit MUST fail (not pass because `a.service` is active).
        let fail = std::process::Command::new("sh")
            .args(["-c", &short_script, "sh", "a.service", "b.service"])
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(!fail.status.success());
        assert!(
            String::from_utf8_lossy(&fail.stderr).contains("b.service did not become active"),
            "{}",
            String::from_utf8_lossy(&fail.stderr)
        );
    }

    #[test]
    fn release_settings_cap_memory_and_cpu_proportionally_to_host() {
        // 1.8 GiB (1843 MiB) / 2 CPU small web host: floor(1843 MiB * 75%) = 1382 MiB, 2 CPU.
        let small = release_settings_for_host(Some(1843 * MIB), Some(2));
        assert_eq!(
            small.get("limits.memory").map(String::as_str),
            Some("1382MiB")
        );
        assert_eq!(small.get("limits.cpu").map(String::as_str), Some("2"));
        assert_eq!(
            small.get("limits.processes").map(String::as_str),
            Some("4096")
        );

        // 7.7 GiB (7884 MiB) / 4 CPU mid host: floor(7884 MiB * 75%) = 5913 MiB, 4 CPU.
        let mid = release_settings_for_host(Some(7884 * MIB), Some(4));
        assert_eq!(
            mid.get("limits.memory").map(String::as_str),
            Some("5913MiB")
        );
        assert_eq!(mid.get("limits.cpu").map(String::as_str), Some("4"));

        // 32 GiB / 16 CPU large host: capped at 8GiB and 4 CPU.
        let large = release_settings_for_host(Some(32 * GIB), Some(16));
        assert_eq!(large.get("limits.memory").map(String::as_str), Some("8GiB"));
        assert_eq!(large.get("limits.cpu").map(String::as_str), Some("4"));

        // Tiny host (400 MiB / 1 CPU, and 512 MiB / 0 CPU): memory floored at 512MiB, CPU floored at 1.
        let tiny = release_settings_for_host(Some(400 * MIB), Some(1));
        assert_eq!(
            tiny.get("limits.memory").map(String::as_str),
            Some("512MiB")
        );
        assert_eq!(tiny.get("limits.cpu").map(String::as_str), Some("1"));
        let zero_cpu = release_settings_for_host(Some(512 * MIB), Some(0));
        assert_eq!(
            zero_cpu.get("limits.memory").map(String::as_str),
            Some("512MiB")
        );
        assert_eq!(zero_cpu.get("limits.cpu").map(String::as_str), Some("1"));

        // Unknown host detection falls back to existing 8GiB / 4 CPU defaults.
        let unknown = release_settings_for_host(None, None);
        assert_eq!(
            unknown.get("limits.memory").map(String::as_str),
            Some("8GiB")
        );
        assert_eq!(unknown.get("limits.cpu").map(String::as_str), Some("4"));

        // `/proc/meminfo` parsing extracts MemTotal in bytes.
        assert_eq!(
            parse_mem_total_bytes("MemTotal:        1887436 kB\nMemFree: 500000 kB\n"),
            Some(1_887_436 * 1024)
        );
        assert_eq!(parse_mem_total_bytes("MemFree: 500000 kB\n"), None);
    }

    #[test]
    fn provider_cli_host_deferred_maintenance_in_conn_clears_on_ineligibility_but_not_reconcile_failure()
     {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("conn");
        let name = container_name(901_505);
        for (project, state) in [
            ("orbit-instances", "Frozen"),
            ("orbit-nested", "Stopped"),
            ("orbit-instances", "Starting"),
            ("orbit-nested", "Stopping"),
        ] {
            let pass = |status: &str| {
                let mut run = instances::Maintenance::development();
                reconcile_dev_containers_with(
                    &mut run,
                    project,
                    std::slice::from_ref(&name),
                    project == "orbit-nested",
                    |_| Ok(Some(status.into())),
                    |_, _, live| {
                        assert_eq!(live, "Running");
                        Err("reconcile failed".into())
                    },
                    "test reconciliation warning",
                );
                run.record(&root, project).unwrap();
                instances::recorded_problems(&root, project)
            };
            let order = crate::executor::instance_lock::hold(901_505);
            let busy = pass("Running");
            assert!(busy.contains_key(&name));
            drop(order);
            assert_eq!(pass("Running"), busy);
            assert!(pass(state).is_empty(), "{project}: {state}");
        }
    }

    #[test]
    fn a_failed_refresh_names_the_deferred_restart_only_on_a_server_without_the_config_route() {
        use conn::ConnServerReconcileOutcome::{Deferred, UpToDate};
        const NO_ROUTE: &str = "conn.unready: the server answered 404 to /api/orbit/config";
        let deferred = |reason| Deferred {
            target: "release".into(),
            reason,
            identity: None,
        };
        for reason in [conn::DeferReason::Busy, conn::DeferReason::ProbeFailed] {
            let outcome = deferred(reason);
            assert_eq!(refresh_problem(&outcome, NO_ROUTE), RESTART_PENDING);
            for error in [
                "conn.provider_refresh_pending",
                "conn.unready: the server answered 502 to /api/orbit/config",
                "conn.unready: the server answered 404 to /api/orbit/providers/refresh",
            ] {
                assert_eq!(refresh_problem(&outcome, error), PROVIDER_REFRESH_PENDING);
            }
        }
        let current = UpToDate {
            target: "release".into(),
            identity: None,
        };
        assert_eq!(
            refresh_problem(&current, NO_ROUTE),
            PROVIDER_REFRESH_PENDING
        );
    }

    #[test]
    fn background_reconciliation_preserves_idle_activity_and_serializes() {
        use std::sync::mpsc;

        use super::super::instance_lock;

        let idle = Duration::from_secs(3600);
        let idle_id = 901_501;
        let active_id = 901_502;
        let expired_id = 901_503;
        let busy_id = 901_504;

        // Real activity on `active_id` must survive recurring reconciliation without advancing.
        drop(instance_lock::hold(active_id));
        let active_at = instance_lock::finished_at(active_id).expect("real activity recorded");

        let expired_at = Instant::now().checked_sub(idle + Duration::from_secs(1));
        if let Some(at) = expired_at {
            instance_lock::set_finished_at_for_test(expired_id, at);
        }

        let names = vec![
            format!("instance-{idle_id}"),
            format!("instance-{active_id}"),
            format!("instance-{expired_id}"),
            "not-an-instance".to_owned(),
        ];

        // Repeated model-forwarding / post-runtime reconciliation passes across Running (ok & err),
        // Stopped, Frozen (skipped), and status lookup failures never advance idle activity.
        for pass in 0..4 {
            reconcile_dev_containers_with(
                &mut instances::Maintenance::default(),
                "orbit-instances",
                &names,
                false,
                |name| match pass {
                    0 => Ok(Some("Running".to_owned())),
                    1 => Ok(Some("Stopped".to_owned())),
                    2 => Ok(Some("Frozen".to_owned())),
                    _ => Err(format!("incus transient error for {name}")),
                },
                |id, _name, _state| {
                    assert!(
                        instance_lock::try_hold_idle(id, idle).is_none(),
                        "in-flight reconciliation must block idle sleep"
                    );
                    if pass == 0 && id == idle_id {
                        return Err("reconcile failure".into());
                    }
                    Ok(())
                },
                "test reconciliation warning",
            );
        }

        assert_eq!(instance_lock::finished_at(idle_id), None);
        assert!(
            instance_lock::try_hold_idle(idle_id, idle).is_some(),
            "idle default must still sleep despite recurring background reconciliation"
        );
        assert_eq!(
            instance_lock::finished_at(active_id),
            Some(active_at),
            "prior real activity timestamp must survive recurring reconciliation"
        );
        assert!(
            instance_lock::try_hold_idle(active_id, idle).is_none(),
            "real activity must continue delaying idle sleep"
        );
        if expired_at.is_some() {
            assert!(
                instance_lock::try_hold_idle(expired_id, idle).is_some(),
                "expired activity must allow idle sleep at cutoff despite maintenance"
            );
        }

        // Lock contention: while reconciliation runs, concurrent orders block until it finishes.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let busy_names = vec![format!("instance-{busy_id}")];
        let worker = std::thread::spawn(move || {
            reconcile_dev_containers_with(
                &mut instances::Maintenance::default(),
                "orbit-instances",
                &busy_names,
                false,
                |_| Ok(Some("Running".to_owned())),
                |id, _, _| {
                    assert!(instance_lock::try_hold_idle(id, idle).is_none());
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                },
                "test reconciliation warning",
            );
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(instance_lock::try_hold_idle(busy_id, idle).is_none());
        let (got_lock_tx, got_lock_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _order = instance_lock::hold(busy_id);
            got_lock_tx.send(()).unwrap();
        });
        assert_eq!(
            got_lock_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "concurrent order must wait while reconciliation holds the Instance lock"
        );
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        got_lock_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        waiter.join().unwrap();
    }
}
