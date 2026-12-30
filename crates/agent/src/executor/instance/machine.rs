//! `instance.create` and `instance.deploy`: the params, their checks, and the Instance's real container as the
//! [`Machine`] the phases run on.

use orbit_proto::nested_fleet::NestedFleet;
use orbit_proto::{ActionError, instance::AgentHomeFile};

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use chrono::Utc;
use orbit_git::{Answer, Worktree};
use serde::Deserialize;
use serde_json::{Value, json};

use super::phases::{self, Machine, Relation, Step, StepFailure, Workspace};
use super::render::{self, Names, Web};
use super::transfer::{SeedArchive, import_seed_archive, own_seed_workspace, prepare_seed};
use super::{
    AGENT_UID, CopyFrom, Environment, FLAVOR, Source, UNBORN, WORKSPACE, address, as_agent,
    bridge_gateway, checkout, container_name, copy, copy_seed, create_from_image, exec, fetch,
    git_at, git_error, in_workspace, incus, mail, mark_checkout, mirror, nested, parse,
    project_mailer, pull_file, push_file, remote_head, snapshot, step_command::StepCommand,
    valid_branch, valid_seed, wait_active, write_env,
};
use crate::executor::Context;
use crate::executor::roles::{Settings, instances};

impl Source {
    fn container(&self) -> String {
        self.replica.as_ref().map_or_else(
            || container_name(self.instance_id),
            orbit_proto::replica::Verified::container,
        )
    }
}

/// Wait up to 60 s on the per-Instance work-tree checkout flock before failing busy.
const LOCK_WAIT_MS: u64 = 60_000;

/// Unique suffix per bundle transfer so concurrent runs in the same agent process never collide on `/tmp`.
fn unique_bundle_tag() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Lock file path passed to `orbit_git::checkout` to serialize work-tree checkouts of one Instance.
/// Whole-order serialization across Instance and Process orders lives in [`crate::executor::instance_lock`].
pub(super) fn checkout_lock_path(s: &Settings, id: u64) -> String {
    format!("{}/instance-{id}.checkout.lock", s.state)
}

/// Where a deploy step leaves its record (Orbit's `.git/orbit-deploy-steps/done/<name>`).
const STEP_RECORDS: &str = "/srv/workspace/.git/orbit-deploy-steps/done";

/// Params of `instance.create`.
#[derive(Debug, Deserialize)]
struct CreateParams {
    instance_id: u64,
    instance_name: String,
    repository_url: String,
    /// The GitHub App's read token for the host's source fetch. A secret.
    #[serde(default)]
    source_token: Option<String>,
    /// Initial native build of a default, at its deployed first-parent commit.
    #[serde(default)]
    build_commit: Option<String>,
    /// The branch to check out; none means the repository's default branch.
    #[serde(default)]
    branch: Option<String>,
    /// The branch a copy's `branch` starts from when the origin lacks it, such as a new task instance's: the Project's
    /// default branch. None starts it at the seed's commit. A nested task copy keeps its seed's inner fleet either way
    /// ([`Container::seed_fleet`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_branch: Option<String>,
    /// The default's seed to copy; none makes the container from the Instance image.
    #[serde(default)]
    source: Option<Source>,
    /// A restricted seed clone's files, installed before its workspace setup. The Hub sends them, also an empty list, for
    /// every task Instance and for no other.
    #[serde(default)]
    agent_home_files: Option<Vec<AgentHomeFile>>,
    /// A default's container from a seed archive in place of the Instance image: an existing seed it adopts.
    #[serde(default)]
    seed_archive: Option<SeedArchive>,
    /// The application folder, which holds `.env`.
    application: String,
    /// The `.env` the Hub rendered and how it merges into the file already there. Secrets.
    environment: Environment,
    /// The databases the create attaches, before the setup steps run; none attaches nothing. Secrets.
    #[serde(default)]
    attachments: Option<super::attach::Attachments>,
    #[serde(default)]
    steps: Vec<Step>,
    /// FrankenPHP's root and application folder; none for a Project that serves no web.
    #[serde(default)]
    web: Option<Web>,
    /// Each Process as `process.create` takes it; `start` names its desired state. They hold environment values.
    #[serde(default)]
    processes: Vec<Value>,
    /// The container's `instance.env`, written before any unit starts.
    #[serde(default)]
    dev_env: super::dev_env::DevEnv,
    /// Take the seed: the Project's default.
    #[serde(default)]
    seed: bool,
    #[serde(default)]
    php_index: super::phpactor::Policy,
    /// The Project's mail setting: `mailpit` (the default) points the stock mailer line at the fleet's Mailpit.
    #[serde(default)]
    mail: mail::Mail,
    /// The active `mail-dev` holder's SMTP listener; absent while the fleet has none.
    #[serde(default)]
    mail_target: Option<orbit_proto::MailTarget>,
    /// The Instance's Conn Server: the node address and port it is published on, its label and project title.
    conn: super::conn::Conn,
    /// The PHP and Bun minors the Instance runs with; none runs the default PHP minor and no Bun.
    #[serde(default)]
    runtime: Option<instances::Selection>,
    /// A nested-fleet Project's fleet: the Instance gets its own inner volume and nesting keys, and its seed is a pair.
    #[serde(default)]
    nested: Option<NestedFleet>,
    /// A nested default staged from the node's matched pair (its newest `base-*` snapshot of both halves) in place of
    /// the Instance image.
    #[serde(default)]
    adopt: Option<nested::Source>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DeployOrigin {
    #[default]
    Manual,
    Auto,
}

impl DeployOrigin {
    fn check_untracked(self, untracked: u32) -> Result<(), ActionError> {
        if matches!(self, Self::Auto) && untracked > 0 {
            return Err(ActionError::coded(
                "deployment.checkout_dirty",
                "the workspace has untracked files",
            ));
        }
        Ok(())
    }
}

/// Params of `instance.deploy`.
#[derive(Debug, Deserialize)]
struct DeployParams {
    instance_id: u64,
    instance_name: String,
    repository_url: String,
    /// The GitHub App's read token the node fetches with; none for a repository the App does not cover. A secret.
    #[serde(default)]
    source_token: Option<String>,
    branch: String,
    /// The commit to deploy; none deploys the branch head.
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    origin: DeployOrigin,
    application: String,
    #[serde(default)]
    php_index: super::phpactor::Policy,
    #[serde(default)]
    steps: Vec<Step>,
    /// Setup step names whose records are preserved in `.git/orbit-deploy-steps/done` during a deploy.
    #[serde(default)]
    preserve_step_records: Vec<String>,
    #[serde(default)]
    web: Option<Web>,
    #[serde(default)]
    processes: Vec<Value>,
    /// The database and WebSocket attachments. They stay out of the seed the deploy
    /// retakes. Secrets.
    #[serde(default)]
    attachments: Option<super::attach::Attachments>,
    /// The PHP and Bun minors the Instance runs with from this deploy on; none keeps what the container records.
    #[serde(default)]
    runtime: Option<instances::Selection>,
    /// A nested-fleet Project's fleet: the deploy checks it before the seed and retakes the seed as a pair.
    #[serde(default)]
    nested: Option<NestedFleet>,
    /// Recorded container IPv4 address used if a deploy has to wake a locally stopped container.
    #[serde(default)]
    address: Option<String>,
    /// Optional `boot.autostart` policy for a development default (`"disable"` sets `"false"`, `"default"` clears it).
    #[serde(default)]
    boot_autostart: Option<String>,
}

fn check_nested(fleet: &NestedFleet) -> Result<(), ActionError> {
    fleet
        .validate()
        .map_err(|e| ActionError::coded("params.nested", format_args!("{e}")))
}

fn check_url(url: &str) -> Result<(), ActionError> {
    if url.starts_with('-') || url.contains(['\n', '\0', ' ']) {
        return Err("params.repository_url is not a repository URL".into());
    }
    Ok(())
}

pub(super) fn valid_step_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn check_steps(steps: &mut [Step]) -> Result<(), ActionError> {
    use orbit_proto::step_limits::{MAX_SETUP_INPUT_BYTES, MAX_SETUP_INPUTS, normalize_input};

    for step in steps.iter_mut() {
        if !valid_step_name(&step.name) {
            return Err(ActionError::coded(
                "params.steps",
                "a step name is not a token",
            ));
        }
        // Every step list keeps one rule: a step runs at most 900 s.
        if !(1..=orbit_proto::step_limits::MAX_TIMEOUT_SECONDS).contains(&step.timeout_seconds) {
            return Err(format!("step {}: timeout out of range", step.name).into());
        }
        let invalid = || {
            ActionError::coded(
                "params.steps",
                format_args!(
                    "step {}: inputs must be at most {MAX_SETUP_INPUTS} distinct workspace paths",
                    step.name
                ),
            )
        };
        if step.inputs.len() > MAX_SETUP_INPUTS {
            return Err(invalid());
        }
        for i in 0..step.inputs.len() {
            let path =
                normalize_input(&step.inputs[i], MAX_SETUP_INPUT_BYTES).ok_or_else(invalid)?;
            if step.inputs[..i].iter().any(|prior| prior == path) {
                return Err(invalid());
            }
            let len = path.len();
            step.inputs[i].truncate(len);
        }
    }
    let timeouts = steps.iter().map(|step| step.timeout_seconds);
    if steps.len() > orbit_proto::step_limits::MAX_STEPS
        || timeouts.sum::<u64>() > orbit_proto::step_limits::MAX_TOTAL_SECONDS
    {
        return Err(ActionError::coded(
            "params.steps",
            "the step list exceeds its size or timeout limit",
        ));
    }
    Ok(())
}

fn check_web(web: Option<&Web>) -> Result<(), ActionError> {
    if let Some(w) = web
        && (w.root.as_deref().is_some_and(|r| !in_workspace(r)) || !in_workspace(&w.application))
    {
        return Err("params.web paths must be inside the workspace".into());
    }
    Ok(())
}

/// Params [`CreateParams`]. Answers `{container, address, branch, commit, from, seed, units, processes, phases}`.
pub fn create(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let mut p: CreateParams = parse(params)?;
    if let Some(commit) = &p.build_commit
        && (!is_commit(commit)
            || !p.seed
            || p.source.is_some()
            || p.seed_archive.is_some()
            || p.branch.is_none()
            || p.nested.is_some())
    {
        return Err("a native build requires a full commit and a fresh non-nested seed".into());
    }
    if p.branch.as_deref().is_some_and(|b| !valid_branch(b)) {
        return Err("params.branch is not a branch name".into());
    }
    if p.base_branch.as_deref().is_some_and(|b| !valid_branch(b)) {
        return Err("params.base_branch is not a branch name".into());
    }
    if p.source.as_ref().is_some_and(|s| !valid_seed(&s.snapshot)) {
        return Err("params.source.snapshot is not seed-<commit>".into());
    }
    if let Some(files) = &p.agent_home_files {
        if p.source.is_none() {
            return Err("agent home files require a seed clone".into());
        }
        super::bootstrap::validate(files)?;
    }
    if p.seed && p.source.is_some() {
        return Err(ActionError::coded(
            "params.seed",
            "only a default takes the seed",
        ));
    }
    if p.seed_archive.is_some() && !p.seed {
        return Err(ActionError::coded(
            "params.seed_archive",
            "only a default comes from a seed archive",
        ));
    }
    if let Some(a) = &p.seed_archive {
        a.check()?;
    }
    if let Some(fleet) = &p.nested {
        if p.seed_archive.is_some() {
            return Err(ActionError::coded(
                "params.nested",
                "a seed archive carries no inner volume",
            ));
        }
        check_nested(fleet)?;
    }
    if let Some(adopt) = &p.adopt {
        if p.nested.is_none() || !p.seed || p.source.is_some() || p.seed_archive.is_some() {
            return Err(ActionError::coded(
                "params.adopt",
                "only a nested default that takes the seed is staged from a source pair",
            ));
        }
        adopt.check()?;
    }
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    check_url(&p.repository_url)?;
    check_steps(&mut p.steps)?;
    check_web(p.web.as_ref())?;
    p.conn.check()?;
    if let Some(a) = &p.attachments {
        a.check()?;
    }
    if let Some(src) = &p.source
        && let Some(replica) = &src.replica
    {
        super::replica::check_copy(
            ctx,
            &src.snapshot,
            replica,
            p.nested.is_some(),
            p.instance_id,
        )?;
    }
    let mut m = Container::new(ctx, p.instance_id, p.instance_name, p.repository_url)?;
    m.token = p.source_token;
    m.conn = Some(p.conn);
    m.build_commit = p.build_commit;
    m.branch = p.branch;
    m.base_branch = p.base_branch;
    m.source = p.source;
    m.agent_home_files = p.agent_home_files;
    m.seed_archive = p.seed_archive;
    m.application = p.application;
    m.environment = Some(p.environment);
    m.mail = p.mail;
    m.mail_target = p.mail_target;
    m.creating = true;
    m.web = p.web;
    m.processes = p.processes;
    m.dev_env = Some(p.dev_env);
    m.runtime = Some(p.runtime.unwrap_or_else(instances::default_selection));
    // A nested-fleet Instance lives in the node's nested project, which admits its nesting keys.
    if p.nested.is_some() {
        m.project = super::nested_project(&ctx.roles);
    }
    m.nested = p.nested;
    m.adopt = p.adopt;
    let source_instance_id = m.source.as_ref().map(|s| s.instance_id);
    let plan = phases::CreatePlan {
        instance_id: p.instance_id,
        source_instance_id,
        steps: &p.steps,
        seed: p.seed,
        php_index: p.php_index,
        attachments: p.attachments.is_some(),
    };
    m.attachments = p.attachments;
    let mut out = phases::create(&mut m, &plan)?;
    m.seed.log(&m.name);
    out["container"] = json!(m.name);
    out["automatic_sleep"] = json!(true);
    Ok(out)
}

/// Params [`DeployParams`]. Answers `{deployed, commit, seed, phases, ...}`.
pub fn deploy(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let mut p: DeployParams = parse(params)?;
    if !valid_branch(&p.branch) || p.branch == UNBORN {
        return Err("params.branch is not a branch name".into());
    }
    if p.commit.as_deref().is_some_and(|c| !is_commit(c)) {
        return Err("params.commit is not a full commit id".into());
    }
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    check_url(&p.repository_url)?;
    check_steps(&mut p.steps)?;
    if p.preserve_step_records
        .iter()
        .any(|name| !valid_step_name(name))
    {
        return Err(ActionError::coded(
            "params.preserve_step_records",
            "a step name is not a token",
        ));
    }
    check_web(p.web.as_ref())?;
    if let Some(a) = &p.attachments {
        a.check()?;
    }
    if let Some(fleet) = &p.nested {
        check_nested(fleet)?;
    }
    let mut m = Container::new(ctx, p.instance_id, p.instance_name, p.repository_url)?;
    m.token = p.source_token;
    m.deploy_origin = p.origin;
    m.nested = p.nested;
    m.branch = Some(p.branch.clone());
    m.application = p.application;
    m.web = p.web;
    m.processes = p.processes;
    let Some(present) = incus::instance(&m.project, &m.name)? else {
        return Err(format!("container {} not found", m.name).into());
    };
    let woke = if present.status != "Running" {
        super::power::ensure_awake(ctx, p.instance_id, p.address.as_deref())?;
        true
    } else {
        false
    };
    let effective_autostart = if ctx.hibernation.never_sleep.contains(&p.instance_id) {
        // Honor Agent's own never_sleep exemption at deploy: restore normal startup semantics.
        Some("default")
    } else {
        p.boot_autostart.as_deref()
    };
    match effective_autostart {
        Some("disable") => {
            let _ = incus::set_boot_autostart(&m.project, &m.name, Some(false))?;
        }
        Some("default") => {
            let _ = incus::set_boot_autostart(&m.project, &m.name, None)?;
        }
        Some(other) => {
            return Err(ActionError::coded(
                "params.boot_autostart",
                format_args!("unsupported boot_autostart policy: {other}"),
            ));
        }
        None => {}
    }
    // A new selection takes effect before the deploy renders and restarts the units.
    if let Some(selection) = &p.runtime {
        super::record_selection(&ctx.roles, FLAVOR, &m.project, &m.name, selection)?;
    }
    let plan = phases::DeployPlan {
        instance_id: p.instance_id,
        branch: &p.branch,
        commit: p.commit.as_deref(),
        php_index: p.php_index,
        steps: &p.steps,
        preserve_step_records: &p.preserve_step_records,
        attachments: p.attachments.is_some(),
    };
    m.attachments = p.attachments;
    // Deploy reads snapshots once during preflight, before seed's own inventories.
    m.seed.skip_preflight = true;
    let mut out = phases::deploy(&mut m, &plan)?;
    m.seed.log(&m.name);
    out["container"] = json!(m.name);
    out["automatic_sleep"] = json!(true);
    if woke {
        out["woke"] = json!(true);
    }
    Ok(out)
}

/// Params of `instance.setup`.
#[derive(Debug, Deserialize)]
struct SetupParams {
    instance_id: u64,
    instance_name: String,
    application: String,
    steps: Vec<Step>,
}

/// `instance.setup`: the Project's setup steps in the running container, from the start of the list ([`phases::setup`]).
/// Answers `{steps, seconds}`.
pub fn setup(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let mut p: SetupParams = parse(params)?;
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    check_steps(&mut p.steps)?;
    let mut m = Container::new(ctx, p.instance_id, p.instance_name, String::new())?;
    m.application = p.application;
    if !incus::exists(&m.project, &m.name)? {
        return Err(ActionError::coded(
            "instance.setup_unavailable",
            format_args!("container {} not found", m.name),
        ));
    }
    m.start_container()?;
    phases::setup(&mut m, &p.steps)
}

/// Params of `instance.source_read`.
#[derive(Debug, Deserialize)]
struct SourceParams {
    instance_id: u64,
}

/// `instance.source_read`: what a development Instance's workspace holds, read-only, so `instance:clone` can take it as
/// a production candidate (Orbit's "Check candidate source"). Answers `{branch, commit, dirty}`.
pub fn source_read(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let p: SourceParams = parse(params)?;
    let mut m = Container::new(ctx, p.instance_id, String::new(), String::new())?;
    if !incus::exists(&m.project, &m.name)? {
        return Err(ActionError::coded(
            "instance.candidate_unavailable",
            format_args!("container {} not found", m.name),
        ));
    }
    m.start_container()?;
    let w = m.workspace()?;
    Ok(json!({"branch": w.branch, "commit": w.head, "dirty": w.dirty}))
}

pub(super) fn is_commit(c: &str) -> bool {
    matches!(c.len(), 40 | 64) && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Default)]
struct SeedTimings {
    skip_preflight: bool,
    inventory: Option<u128>,
    stop_units: u128,
    stop_guests: u128,
    compact: u128,
    trim: u128,
    sync: u128,
    inner_snapshot: u128,
    root_snapshot: u128,
    promote: u128,
    resume: u128,
    prune: u128,
}

impl SeedTimings {
    fn log(&self, container: &str) {
        if let Some(inventory_ms) = self.inventory {
            tracing::info!(
                container,
                inventory_ms,
                stop_units_ms = self.stop_units,
                stop_guests_ms = self.stop_guests,
                compact_ms = self.compact,
                trim_ms = self.trim,
                sync_ms = self.sync,
                inner_snapshot_ms = self.inner_snapshot,
                root_snapshot_ms = self.root_snapshot,
                promote_ms = self.promote,
                resume_ms = self.resume,
                prune_ms = self.prune,
                "instance seed timings"
            );
        }
    }
}

/// An Instance's container on this node.
struct Container<'a> {
    ctx: &'a Context,
    id: u64,
    instance_name: String,
    project: String,
    name: String,
    mirror: String,
    url: String,
    /// The GitHub App token the node fetches with, and at create the one the workspace gets.
    token: Option<String>,
    branch: Option<String>,
    /// A create's base branch, where a copy's branch the origin lacks starts ([`CreateParams::base_branch`]).
    base_branch: Option<String>,
    deploy_origin: DeployOrigin,
    /// Only a deploy fetch can establish the trusted main revision for root tooling.
    tool_commit: Option<String>,
    build_commit: Option<String>,
    source: Option<Source>,
    /// Minted only by an exclusive Incus copy in this create, never recovered from the container.
    fresh_task: Option<nested::FreshTask>,
    agent_home_files: Option<Vec<AgentHomeFile>>,
    seed_archive: Option<SeedArchive>,
    application: String,
    environment: Option<Environment>,
    web: Option<Web>,
    processes: Vec<Value>,
    /// A create's `instance.env`.
    dev_env: Option<super::dev_env::DevEnv>,
    /// The units [`Machine::start_units`] waited for, which the check reads again.
    units: Vec<String>,
    mail: mail::Mail,
    mail_target: Option<orbit_proto::MailTarget>,
    /// This is `instance.create`, whose `mail` phase alone decides the mail path.
    creating: bool,
    /// A create's Conn Server.
    conn: Option<super::conn::Conn>,
    /// The databases a create attaches.
    attachments: Option<super::attach::Attachments>,
    /// Laravel's cached configuration while [`Machine::detach`] holds it out of the container: it holds the
    /// attachments' values.
    config_cache: Option<(Vec<u8>, incus::Owner)>,
    /// Whether stale step records in [`STEP_RECORDS`] have already been pruned during this action.
    step_records_pruned: bool,
    /// Host mirror fetch started concurrently with container creation so the network round-trip overlaps boot.
    prefetched: Option<std::thread::JoinHandle<Result<Option<super::Start>, String>>>,
    copy_ms: (u128, u128, u128),
    /// A create's PHP and Bun minors, recorded on the container as soon as it exists.
    runtime: Option<instances::Selection>,
    /// A nested-fleet Instance's fleet ([`super::nested`]).
    nested: Option<NestedFleet>,
    /// The inner guests the seed take stopped, which start again with the units.
    stopped_guests: Vec<String>,
    seed: SeedTimings,
    /// A staged nested default's source pair ([`nested::Source`]).
    adopt: Option<nested::Source>,
}

/// Incus serializes proxy startup. Overlap one device update with independent
/// guest work and always settle both before the next device update or rollback.
fn join_proxy<T>(
    publish: impl FnOnce() -> Result<(), String> + Send,
    work: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    std::thread::scope(|scope| {
        let proxy = scope.spawn(publish);
        let result = work();
        proxy.join().map_err(|_| "Conn proxy worker panicked")??;
        result
    })
}

// Only a confirmed missing branch permits the base fetch. Both fetches use the
// same credential and any transport failure reaches checkout through the join.
fn fetch_start(
    mirror: &str,
    url: &str,
    branch: &str,
    required: bool,
    base: Option<&str>,
    token: Option<&str>,
) -> Result<Option<super::Start>, String> {
    let fetched = fetch(mirror, url, branch, required, token)?;
    super::checkout_start(branch, fetched, base, |b| {
        fetch(mirror, url, b, false, token)
    })
}

impl Drop for Container<'_> {
    fn drop(&mut self) {
        if let Some(handle) = self.prefetched.take() {
            let _ = handle.join();
        }
    }
}

impl<'a> Container<'a> {
    /// The Instance's container, in the project it is in ([`super::project_of`]); a create names its own.
    fn new(
        ctx: &'a Context,
        id: u64,
        instance_name: String,
        url: String,
    ) -> Result<Self, ActionError> {
        Ok(Self {
            ctx,
            id,
            instance_name,
            project: super::project_of(&ctx.roles, id)?,
            name: container_name(id),
            mirror: mirror(&ctx.roles, id),
            url,
            token: None,
            branch: None,
            base_branch: None,
            deploy_origin: DeployOrigin::Manual,
            tool_commit: None,
            build_commit: None,
            source: None,
            fresh_task: None,
            agent_home_files: None,
            seed_archive: None,
            application: WORKSPACE.to_owned(),
            environment: None,
            web: None,
            processes: Vec::new(),
            dev_env: None,
            units: Vec::new(),
            mail: mail::Mail::default(),
            mail_target: None,
            creating: false,
            conn: None,
            attachments: None,
            config_cache: None,
            step_records_pruned: false,
            prefetched: None,
            copy_ms: Default::default(),
            runtime: None,
            nested: None,
            stopped_guests: Vec::new(),
            seed: SeedTimings::default(),
            adopt: None,
        })
    }

    /// Starts `units` again and waits until they are active.
    fn start_units_again(&self, units: &[String]) -> Result<(), ActionError> {
        if units.is_empty() {
            return Ok(());
        }
        let mut start = vec!["systemctl", "start", "--"];
        start.extend(units.iter().map(String::as_str));
        exec(&self.project, &self.name, 120, &start)?;
        // Review note on Orbit's chart: a unit that fails only on the start after the seed is caught here.
        Ok(wait_active(&self.project, &self.name, units)?)
    }

    /// Whether the Instance's resolved project can hold the shared package cache ([`super::shares_pkg_cache`]). A
    /// standalone setup or source read names no fleet (`nested` stays empty), so the project decides, not `nested`.
    fn shares_pkg_cache(&self) -> bool {
        self.shares_pkg_cache_on(instances::in_container())
    }

    /// [`Self::shares_pkg_cache`] on a node that is (`node_in_container`) or is not a container.
    fn shares_pkg_cache_on(&self, node_in_container: bool) -> bool {
        super::shares_pkg_cache(&self.ctx.roles, &self.project, node_in_container)
    }

    fn snapshot_inventory(&self) -> Result<Vec<String>, ActionError> {
        let container = incus::instance(&self.project, &self.name)?
            .ok_or_else(|| format!("container {} not found", self.name))?
            .snapshots;
        let Some(inner) = self.inner() else {
            return Ok(container);
        };
        // What a run cut off between a pair's two halves left is put right first, so the rules see whole pairs only.
        let volume = inner.snapshots()?;
        let repair = nested::reconcile(&container, &volume);
        if repair == nested::Repair::default() {
            return Ok(nested::paired(container, &volume));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        for (from, to) in &repair.complete {
            orbit_incus::Local::default()
                .snapshot_rename(&self.project, &self.name, from, to, deadline)
                .map_err(incus::incus_error)?;
        }
        for name in &repair.drop_container {
            snapshot(&self.project, &self.name, name, orbit_incus::State::Absent)?;
        }
        for name in &repair.drop_volume {
            inner.snapshot_delete(name)?;
        }
        let container = incus::instance(&self.project, &self.name)?
            .ok_or_else(|| format!("container {} not found", self.name))?
            .snapshots;
        Ok(nested::paired(container, &inner.snapshots()?))
    }

    /// The Instance's inner volume, for a nested-fleet Instance.
    fn inner(&self) -> Option<nested::Inner> {
        self.nested.as_ref().map(|_| nested::Inner {
            project: self.project.clone(),
            pool: instances::pool(&self.ctx.roles, FLAVOR),
            id: self.id,
        })
    }

    /// The seed's commit, when this is a new nested task copy: its branch, which the origin lacks, starts at the base
    /// branch's head, while its inner fleet stays the one its seed was proved with. The commit comes from the snapshot
    /// the copy was made of, a local seed's or a verified replica's. None for every other Instance, whose fleet follows
    /// its checkout: a default, a feature copy, and a task whose branch the origin already has. The mirror still answers
    /// that when a resumed create skips the checkout.
    fn seed_fleet(&self) -> Result<Option<&str>, ActionError> {
        let (Some(_), Some(source), Some(_)) = (&self.nested, &self.source, &self.agent_home_files)
        else {
            return Ok(None);
        };
        let on_origin = mirror_has_branch(&self.mirror, self.branch()?)
            .map_err(|e| super::fleet::unhealthy("checkout", e))?;
        if on_origin {
            return Ok(None);
        }
        source
            .snapshot
            .strip_prefix("seed-")
            .map(Some)
            .ok_or_else(|| "params.source.snapshot is not seed-<commit>".into())
    }

    fn feature_memory(
        &self,
        fleet: &NestedFleet,
        source: &Source,
    ) -> Result<nested::FeatureMemory, ActionError> {
        let memory = nested::FeatureMemory::resolve(&self.ctx.roles, fleet)?;
        if source.replica.is_some() {
            // A ready generation can outlive a cap change or a change in the Project's request.
            super::replica::check_memory(&memory, super::host_mem_bytes())?;
        }
        Ok(memory)
    }

    /// Before a nested container's first start (or any start while it is stopped): a default's empty inner volume, the
    /// volume attached, the nesting keys and the limits. A copy's volume came with [`Machine::make_container`]. A
    /// running container only gets its CPU limit.
    fn prepare_nested(&self) -> Result<(), ActionError> {
        let (Some(fleet), Some(inner)) = (&self.nested, self.inner()) else {
            return Ok(());
        };
        let Some(container) = incus::instance(&self.project, &self.name)? else {
            return Ok(());
        };
        let running = container.status == "Running";
        let memory = match &self.source {
            Some(src) => self.feature_memory(fleet, src)?.for_start(
                container.config.get("limits.memory").map(String::as_str),
                running,
            )?,
            None => fleet.memory().to_owned(),
        };
        let cpus = super::host_nested_cpus()?;
        if running {
            // One made before the node's CPU limit changed. What starts next reads it for Conn Server's unit.
            nested::ensure_cpus(None, &self.project, &self.name, &cpus)?;
            return Ok(());
        }
        // A copy's and a staged default's volume came with the container; a default from the image gets an empty one.
        if self.source.is_none() && self.adopt.is_none() {
            inner.ensure_empty(fleet)?;
        }
        inner.configure(&self.name, fleet, &memory, &cpus)
    }

    fn worktree_state(&self) -> Result<WorktreeState, ActionError> {
        let at = git_at(&self.project, &self.name)?;
        read_worktree(&orbit_git::NodeSystem::new(), WORKSPACE, Some(&at))
    }

    /// Laravel's cached configuration in the application folder.
    fn config_cache_path(&self) -> String {
        format!("{}/bootstrap/cache/config.php", self.application)
    }

    fn branch(&self) -> Result<&str, ActionError> {
        self.branch
            .as_deref()
            .ok_or_else(|| "the Instance has no branch yet".into())
    }

    /// The Process params as `process.install_instance_definitions` and `process.start` take them.
    fn process_params(&self, start: bool) -> Vec<Value> {
        self.processes
            .iter()
            .map(|p| {
                let mut p = p.clone();
                p["start"] = json!(start);
                p["instance_id"] = json!(self.id);
                p
            })
            .collect()
    }
}

/// Whether `wanted` lies on `refs/heads/<branch>`'s first-parent chain in the node mirror, read through
/// `orbit_git::history_read`.
pub(super) fn mirror_has_first_parent(
    mirror: &str,
    branch: &str,
    wanted: &str,
) -> Result<bool, ActionError> {
    let refname = format!("refs/heads/{branch}");
    let history = orbit_git::history_read(
        &orbit_git::NodeSystem::new(),
        &orbit_git::HistoryInput::new(
            mirror,
            vec![orbit_git::HistoryQuery::FirstParent {
                reference: refname.to_string(),
                commit: wanted.to_string(),
            }],
        )
        .map_err(git_error)?,
    )
    .map_err(git_error)?;
    match history.answers.as_slice() {
        [Answer::Bool(on_chain)] => Ok(*on_chain),
        other => Err(format!("unexpected history_read answer: {other:?}").into()),
    }
}

/// Whether `wanted` lies on `branch`'s first-parent chain in the mirror, for a caller that builds on the answer. A
/// mirror that holds no such branch holds no commit on it: that is "no". An error is the mirror failing to answer,
/// and never "no".
fn mirror_on_branch(mirror: &str, branch: &str, wanted: &str) -> Result<bool, String> {
    if !mirror_has_branch(mirror, branch)? {
        return Ok(false);
    }
    mirror_has_first_parent(mirror, branch, wanted).map_err(|e| e.to_string())
}

/// Whether the mirror holds `branch`, which it does once a fetch found it on the origin. An error is never "no".
fn mirror_has_branch(mirror: &str, branch: &str) -> Result<bool, String> {
    let history = orbit_git::history_read(
        &orbit_git::NodeSystem::new(),
        &orbit_git::HistoryInput::new(
            mirror,
            vec![orbit_git::HistoryQuery::Ref(format!("refs/heads/{branch}"))],
        )
        .map_err(git_error)?,
    )
    .map_err(git_error)?;
    match history.answers.as_slice() {
        [Answer::Commit(commit)] => Ok(commit.is_some()),
        other => Err(format!("unexpected history_read answer: {other:?}")),
    }
}

/// How `head` relates to `commit` in the node's mirror, read through `orbit_git::history_read`.
fn mirror_relation(mirror: &str, head: &str, commit: &str) -> Result<Relation, ActionError> {
    if head == commit {
        return Ok(Relation::At);
    }
    if !is_commit(head) {
        return Ok(Relation::Diverged);
    }
    let system = orbit_git::NodeSystem::new();
    let held = orbit_git::history_read(
        &system,
        &orbit_git::HistoryInput::new(
            mirror,
            vec![orbit_git::HistoryQuery::Holds(vec![head.to_string()])],
        )
        .map_err(git_error)?,
    )
    .map_err(git_error)?;
    let has_head = matches!(held.answers.as_slice(), [Answer::Commits(found)] if !found.is_empty());
    if !has_head {
        // The workspace holds commits the branch never had.
        return Ok(Relation::Diverged);
    }
    let ancestry = orbit_git::history_read(
        &system,
        &orbit_git::HistoryInput::new(
            mirror,
            vec![
                orbit_git::HistoryQuery::IsAncestor([head.to_string(), commit.to_string()]),
                orbit_git::HistoryQuery::IsAncestor([commit.to_string(), head.to_string()]),
            ],
        )
        .map_err(git_error)?,
    )
    .map_err(git_error)?;
    match ancestry.answers.as_slice() {
        [Answer::Bool(true), _] => Ok(Relation::Behind),
        [Answer::Bool(false), Answer::Bool(true)] => Ok(Relation::Ahead),
        [Answer::Bool(false), Answer::Bool(false)] => Ok(Relation::Diverged),
        other => Err(format!("unexpected history_read answer: {other:?}").into()),
    }
}

/// State of one work tree, read through `orbit_git::worktree_read`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeState {
    workspace: Workspace,
    untracked: u32,
}

fn read_worktree(
    system: &orbit_git::NodeSystem,
    worktree: &str,
    at: Option<&orbit_git::At>,
) -> Result<WorktreeState, ActionError> {
    let input = orbit_git::WorktreeInput::counts(worktree, at.cloned()).map_err(git_error)?;
    let read = orbit_git::worktree_read(system, &input).map_err(git_error)?;
    match read {
        Worktree::Counted {
            head,
            branch,
            modified,
            untracked,
            ..
        } => Ok(WorktreeState {
            workspace: Workspace {
                branch,
                head,
                dirty: modified > 0,
            },
            untracked,
        }),
        Worktree::Absent => Err(format!("workspace {worktree} not found").into()),
        other => Err(format!("unexpected worktree_read answer: {other:?}").into()),
    }
}

fn worktree_is_ancestor(
    system: &orbit_git::NodeSystem,
    worktree: &str,
    at: Option<&orbit_git::At>,
    ancestor: &str,
    descendant: &str,
) -> Result<bool, ActionError> {
    let input = orbit_git::HistoryInput::new(
        worktree,
        vec![orbit_git::HistoryQuery::IsAncestor([
            ancestor.to_owned(),
            descendant.to_owned(),
        ])],
    )
    .map_err(git_error)?
    .at(at.cloned());
    let history = orbit_git::history_read(system, &input).map_err(git_error)?;
    match history.answers.as_slice() {
        [Answer::Bool(ok)] => Ok(*ok),
        other => Err(format!("unexpected history_read answer: {other:?}").into()),
    }
}

/// Where a deploy checkout runs: a container work tree (`at: Some`) or a host work tree (`at: None`
/// in unit tests), serialized by an exclusive `flock` on `lock_file`.
struct WorktreeTarget<'a> {
    worktree: &'a str,
    lock_file: &'a str,
    lock_wait_ms: u64,
    at: Option<orbit_git::At>,
}

/// Container/work-tree branch wrapper for deploy (ported from `apps/agent/crates/instance/src/checkout.rs`
/// `branch`, using `orbit_git::worktree_read`, `orbit_git::history_read`, and `orbit_git::checkout`):
///
/// 1. Refuses tracked changes (`deployment.checkout_dirty`), wrong branch or non-fast-forward ancestry
///    (`deployment.branch_diverged`).
/// 2. Checks out `commit` on `branch` through `orbit_git::checkout` (`recreate: true`) holding the
///    exclusive `flock` on `lock_file` (waiting up to `lock_wait_ms`) with `from_checkout` so any
///    tracked change or revision shift between inspection and checkout fails `deployment.checkout_dirty`.
/// 3. Verifies the checked-out branch and commit read back as requested.
/// 4. Manual deploys clean untracked, non-ignored files and report how many were removed.
///    Automatic deploys refuse untracked files and skip the clean.
fn checkout_worktree(
    system: &orbit_git::NodeSystem,
    target: &WorktreeTarget<'_>,
    branch: &str,
    commit: &str,
    origin: DeployOrigin,
) -> Result<u32, ActionError> {
    if let Some(parent) = std::path::Path::new(target.lock_file).parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create lock folder {}: {e}", parent.display()))?;
    }
    let before = read_worktree(system, target.worktree, target.at.as_ref())?;
    if before.workspace.dirty {
        return Err(ActionError::coded(
            "deployment.checkout_dirty",
            "the workspace has tracked changes",
        ));
    }
    origin.check_untracked(before.untracked)?;
    let Some(before_head) = before.workspace.head else {
        return Err(ActionError::coded(
            "deployment.branch_diverged",
            "the workspace has no commit",
        ));
    };
    if before.workspace.branch.as_deref() != Some(branch)
        || !worktree_is_ancestor(
            system,
            target.worktree,
            target.at.as_ref(),
            &before_head,
            commit,
        )?
    {
        return Err(ActionError::coded(
            "deployment.branch_diverged",
            "the commit does not fast-forward the workspace",
        ));
    }
    let order = orbit_git::CheckoutInput::on_branch(target.worktree, branch, target.at.clone())
        .and_then(|input| input.starting_at(commit))
        .and_then(|input| input.recreating(branch, &before_head))
        .and_then(|input| input.under_lock(target.lock_file, target.lock_wait_ms))
        .map_err(git_error)?;
    let checked = orbit_git::checkout(system, &order).map_err(|failure| match failure.code {
        "git.checkout_changed" => ActionError::coded(
            "deployment.checkout_dirty",
            format_args!("{}", failure.detail),
        ),
        "git.checkout_busy" => ActionError::coded(
            "instance.lifecycle_busy",
            format_args!("{}", failure.detail),
        ),
        _ => git_error(failure).into(),
    })?;
    if checked.branch.as_deref() != Some(branch) || checked.head.as_deref() != Some(commit) {
        return Err(ActionError::coded(
            "deployment.branch_changed",
            format_args!(
                "the workspace is at {:?} on {:?}, expected {branch} at {commit}",
                checked.head, checked.branch
            ),
        ));
    }
    let after = read_worktree(system, target.worktree, target.at.as_ref())?;
    if after.workspace.branch.as_deref() != Some(branch)
        || after.workspace.head.as_deref() != Some(commit)
    {
        return Err(ActionError::coded(
            "deployment.branch_changed",
            format_args!(
                "the workspace is at {:?} on {:?}, expected {branch} at {commit}",
                after.workspace.head, after.workspace.branch
            ),
        ));
    }
    if matches!(origin, DeployOrigin::Auto) {
        origin.check_untracked(after.untracked)?;
        return Ok(0);
    }
    // Keep .env and ignored files when a manual deploy cleans the seed workspace.
    let clean_order =
        orbit_git::CheckoutInput::on_branch(target.worktree, branch, target.at.clone())
            .and_then(|input| {
                input
                    .cleaning()
                    .under_lock(target.lock_file, target.lock_wait_ms)
            })
            .map_err(git_error)?;
    let cleaned =
        orbit_git::checkout(system, &clean_order).map_err(|failure| match failure.code {
            "git.checkout_busy" => ActionError::coded(
                "instance.lifecycle_busy",
                format_args!("{}", failure.detail),
            ),
            _ => format!("the clean failed: {}", git_error(failure)).into(),
        })?;
    if cleaned.branch.as_deref() != Some(branch) || cleaned.head.as_deref() != Some(commit) {
        return Err(ActionError::coded(
            "deployment.branch_changed",
            format_args!(
                "the workspace is at {:?} on {:?}, expected {branch} at {commit}",
                cleaned.head, cleaned.branch
            ),
        ));
    }
    Ok(after.untracked)
}

/// Takes the container's snapshot `name` with the default's model credentials out of it, and puts them back after, also
/// when the snapshot fails. A seed must never let a copy reuse its default Instance's model credentials.
fn snapshot_without_secrets(project: &str, container: &str, name: &str) -> Result<(), ActionError> {
    let client = orbit_incus::Local::default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let saved =
        super::rebind::pull_and_delete_snapshot_secrets(&client, project, container, deadline)?;
    let taken = snapshot(project, container, name, orbit_incus::State::Present);
    let restored = super::rebind::restore_snapshot_secrets(
        &client,
        project,
        container,
        &saved,
        std::time::Instant::now() + std::time::Duration::from_secs(30),
    );
    match (taken, restored) {
        (Ok(_), Ok(())) => Ok(()),
        (Ok(_), Err(restore_err)) => Err(restore_err.into()),
        (Err(take_err), Ok(())) => Err(take_err.into()),
        (Err(take_err), Err(restore_err)) => Err(format!(
            "{take_err}; restoring snapshot credentials failed too: {restore_err}"
        )
        .into()),
    }
}

pub(super) fn snapshot_inner(
    run: impl FnOnce(&[&str]) -> Result<(), ActionError>,
    create: impl FnOnce() -> Result<(), ActionError>,
) -> Result<(), ActionError> {
    // ZFS flushes native roots in-kernel, but with zfs.block_mode=true it sees only a zvol.
    // Use syncfs on the mounted Btrfs filesystem to flush its dirty pages before the snapshot.
    run(&["sync", "-f", orbit_proto::nested_fleet::MOUNT])?;
    create()
}

impl Container<'_> {
    fn is_replica_copy(&self) -> bool {
        self.source.as_ref().is_some_and(|s| s.replica.is_some())
    }

    // A copy inherits its source's minors. Record its own even when rewrite will publish the files.
    fn record_create_runtime(
        &self,
        config: impl FnOnce(&instances::Selection) -> Result<bool, ActionError>,
        publish: impl FnOnce(&instances::Selection, bool) -> Result<bool, ActionError>,
    ) -> Result<(), ActionError> {
        if let Some(selection) = &self.runtime {
            let running = config(selection)?;
            if !self.is_replica_copy() {
                publish(selection, running)?;
            }
        }
        Ok(())
    }

    fn rebind_before_start(
        &self,
        stopped: bool,
        rewrite: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        // Re-evaluate on retry even when make_container was skipped.
        if self.seed_archive.is_some() || self.is_replica_copy() {
            rewrite()?;
        } else if stopped {
            super::rebind::sync_model_env(self.ctx, &self.project, &self.name)?;
        }
        Ok(())
    }
}

// Restricted clones can carry arbitrary home files. The task extension reserves its own branch
// and installs its executable receipt helper before handing the workspace to an agent.
pub(super) fn task_bootstrap(
    name: &str,
    branch: Option<&str>,
    files: Option<&[AgentHomeFile]>,
) -> bool {
    let Some((id, nonce)) = name.strip_prefix("task-").and_then(|s| s.split_once('-')) else {
        return false;
    };
    id.parse::<i64>().is_ok_and(|id| id > 0)
        && nonce.len() == 32
        && uuid::Uuid::try_parse(nonce).is_ok()
        && branch == Some(name)
        && files.is_some_and(|files| {
            files
                .iter()
                .any(|file| file.path == ".orbit/orbit-receipt" && file.executable)
        })
}

impl Machine for Container<'_> {
    fn container_exists(&mut self) -> Result<bool, ActionError> {
        Ok(incus::exists(&self.project, &self.name)?)
    }

    fn make_container(&mut self) -> Result<String, ActionError> {
        // Overlap the host-side remote fetch with container cloning and systemd boot when the target branch is known.
        if self.prefetched.is_none()
            && let Some(branch) = self.branch.clone()
        {
            let mirror = self.mirror.clone();
            let url = self.url.clone();
            let required = self.source.is_none();
            let token = self.token.clone();
            let base = self.base_branch.clone();
            self.prefetched = Some(std::thread::spawn(move || {
                fetch_start(
                    &mirror,
                    &url,
                    &branch,
                    required,
                    base.as_deref(),
                    token.as_deref(),
                )
            }));
        }
        let mut copy = Instant::now();
        let mut inner_copy_ms = 0;
        let from = match (&self.source, &self.seed_archive) {
            (None, Some(archive)) => {
                import_seed_archive(self.ctx, &self.project, &self.name, archive)?
            }
            (None, None) => match (&self.adopt, self.inner().zip(self.nested.as_ref())) {
                (Some(src), Some((inner, fleet))) => {
                    let pair = src.newest_pair()?;
                    // The inner half first: the container's copy names the Instance's own volume.
                    inner.copy_from_source(src, &pair)?;
                    inner_copy_ms = copy.elapsed().as_millis();
                    copy = Instant::now();

                    copy_seed(
                        &self.ctx.roles,
                        &self.project,
                        self.id,
                        &self.name,
                        &CopyFrom {
                            project: &src.project,
                            instance: &src.instance,
                            snapshot: &pair.snapshot,
                        },
                        Some(nested::Own {
                            pool: &inner.pool,
                            memory: fleet.memory().to_owned(),
                            cpus: super::host_nested_cpus()?,
                        }),
                        false,
                    )?;
                    "adopt"
                }
                // A nested Instance is a staged default (adopted) or a copy; the nested project has no Instance image.
                (None, Some(_)) => {
                    return Err(ActionError::coded(
                        "instance.nested_source_unpaired",
                        "a nested Instance is adopted from its node's nested_fleet_source or copied from its default",
                    ));
                }
                _ => create_from_image(&self.ctx.roles, FLAVOR, &self.name, None)?,
            },
            (Some(src), _) => {
                // The inner half first: the container's copy names the copy's own volume.
                let inner = self.inner().zip(self.nested.as_ref());
                let limits = if let Some((inner, fleet)) = &inner {
                    let memory = self.feature_memory(fleet, src)?;
                    if let Some(replica) = &src.replica {
                        inner.copy_snapshot(&replica.volume(), &src.snapshot)?;
                    } else {
                        inner.copy_from(src.instance_id, &src.snapshot)?;
                    }

                    inner_copy_ms = copy.elapsed().as_millis();
                    copy = Instant::now();
                    Some(nested::Own {
                        pool: inner.pool.as_str(),
                        memory: memory.limit,
                        cpus: super::host_nested_cpus()?,
                    })
                } else {
                    None
                };
                let task = inner.is_some()
                    && src.replica.is_some()
                    && task_bootstrap(
                        &self.instance_name,
                        self.branch.as_deref(),
                        self.agent_home_files.as_deref(),
                    );
                self.fresh_task = copy_seed(
                    &self.ctx.roles,
                    &self.project,
                    self.id,
                    &self.name,
                    &CopyFrom {
                        project: &self.project,
                        instance: &src.container(),
                        snapshot: &src.snapshot,
                    },
                    limits,
                    task,
                )?;
                "seed"
            }
        };
        let root_copy_ms = copy.elapsed().as_millis();
        let runtime = Instant::now();
        let (s, project, name) = (&self.ctx.roles, &self.project, &self.name);
        // Before it can run: until the mark is there, the node takes it for a container without restrictions, which
        // shares its compiled code with those.
        if self.agent_home_files.is_some() {
            super::github::mark_restricted(project, name)?;
        }
        self.record_create_runtime(
            |sel| super::record_selection_config(s, project, name, sel).map(|(_, running)| running),
            |sel, running| super::publish_selection(s, FLAVOR, project, name, sel, running),
        )?;
        self.copy_ms = (inner_copy_ms, root_copy_ms, runtime.elapsed().as_millis());
        Ok(from.to_owned())
    }

    fn rollback_fresh_task(&mut self) -> Result<(), ActionError> {
        let Some(task) = self.fresh_task.take() else {
            return Ok(());
        };
        let (Some(inner), Some(fleet)) = (self.inner(), &self.nested) else {
            return Err("missing task fleet".into());
        };
        let mut outer = nested::Running {
            project: &self.project,
            name: &self.name,
        };
        let phases = orbit_proto::phases::Phases::default();
        let cleaned = task
            .rollback(&self.ctx.roles, &inner, fleet, &mut outer, None, &phases)
            .and_then(|()| {
                super::forget_development(self.ctx, self.id, &self.project, &self.name, &phases)
            });
        // The create fails whatever the cleanup does, so no answer carries these.
        tracing::info!(
            instance_id = self.id,
            ok = cleaned.is_ok(),
            phases = %phases.to_value(),
            "task copy cleanup"
        );
        cleaned
    }

    fn start_container(&mut self) -> Result<(), ActionError> {
        let mut mark = Instant::now();
        let mut elapsed_ms = || {
            let now = Instant::now();
            let ms = now.duration_since(mark).as_millis();
            mark = now;
            ms
        };
        let (scrub_ms, rebind_ms, unshift_start_ms, systemd_ms);
        self.prepare_nested()?;
        // A copy's files and a staged default's still carry their source's ID map.
        let unshift = match (&self.source, &self.adopt) {
            (Some(s), _) => Some((self.project.clone(), s.container())),
            (None, Some(a)) => Some((a.project.clone(), a.instance.clone())),
            (None, None) => None,
        };
        if unshift.is_some() || self.seed_archive.is_some() {
            let present = incus::instance(&self.project, &self.name)?
                .ok_or_else(|| format!("container {} not found", self.name))?;
            if let Some(archive) = &self.seed_archive {
                prepare_seed(self.ctx, &self.project, &self.name, archive)?;
            }
            let stopped = present.status != "Running";
            // A copy and an adopted seed are still another container's machine: before the first start each gets its
            // own machine id, starts none of the default's units at boot and keeps none of its credentials.
            if stopped {
                copy::prepare_boot_units(
                    &mut copy::Container {
                        project: &self.project,
                        name: &self.name,
                    },
                    &self.ctx.roles.prefix,
                )?;
                super::github::remove_pushed_credentials(
                    &orbit_incus::Local::default(),
                    &self.ctx.roles.prefix,
                    &self.project,
                    &self.name,
                )?;
                if self.agent_home_files.is_some() {
                    super::github::restrict(&self.project, &self.name)?;
                    // A restricted clone serves another user: it keeps none of the default's personal state, as a
                    // replica from another node does not.
                    copy::scrub_home_state(&mut copy::Container {
                        project: &self.project,
                        name: &self.name,
                    })?;
                }
                copy::remove_foreign_conn_state(
                    &mut copy::Container {
                        project: &self.project,
                        name: &self.name,
                    },
                    self.id,
                )?;
                if self.is_replica_copy() {
                    super::replica::prepare_feature(
                        &self.project,
                        &self.name,
                        &self.ctx.roles.prefix,
                        self.inner()
                            .as_ref()
                            .map(|inner| (inner.pool.as_str(), self.id)),
                    )?;
                } else {
                    // Never inherit `boot.autostart=false` from a default's seed snapshot onto a copy or staged
                    // default: keep Incus's normal last-power-state behavior.
                    let _ = incus::set_boot_autostart(&self.project, &self.name, None)?;
                }
                super::write_machine_id(&self.project, &self.name, &present)?;
                // Boot with the copy's identity, without either of the seed's listeners.
                if let Some(conn) = &self.conn {
                    super::conn::prepare_copy(
                        &self.ctx.roles,
                        &self.project,
                        &self.name,
                        self.id,
                        conn,
                    )?;
                }
            }
            scrub_ms = elapsed_ms();
            self.rebind_before_start(stopped, || {
                super::rebind::rewrite(self.ctx, &self.project, &self.name, self.web.as_ref())
            })?;
            rebind_ms = elapsed_ms();
            nested::unshift_start(
                &self.project,
                &self.name,
                unshift.as_ref().map(|(p, i)| (p.as_str(), i.as_str())),
                stopped,
                self.inner().as_ref().map(|inner| inner.pool.as_str()),
            )?;
            unshift_start_ms = elapsed_ms();
            let (project, name) = (&self.project, &self.name);
            let wait = || {
                let t = Instant::now();
                super::wait_systemd(project, name)?;
                Ok::<_, String>(t.elapsed().as_millis())
            };
            systemd_ms = if stopped && let Some(conn) = &self.conn {
                join_proxy(|| super::conn::publish_udp(project, name, conn), wait)?
            } else {
                wait()?
            };
            let udp_and_systemd_ms = elapsed_ms();
            tracing::info!(udp_and_systemd_ms, "boot ready");
            if let Some(files) = &self.agent_home_files {
                // Boot establishes the clone's UID map. Install before checkout, project steps, or Conn.
                super::bootstrap::install(
                    &self.project,
                    &self.name,
                    files,
                    Instant::now() + std::time::Duration::from_secs(300),
                )?;
            }
            if self.seed_archive.is_some() {
                own_seed_workspace(|argv| incus::exec(&self.project, &self.name, 120, argv))?;
            }
        } else {
            scrub_ms = elapsed_ms();
            rebind_ms = 0;
            if self.creating {
                super::power::ensure_created_awake(self.ctx, self.id)?;
            } else {
                super::power::ensure_awake(self.ctx, self.id, None)?;
            }
            unshift_start_ms = elapsed_ms();
            systemd_ms = 0;
        }
        instances::converge_vp_home(&self.ctx.roles.prefix, &self.project, &self.name)?;
        if self.shares_pkg_cache() {
            instances::prepare_pkg_cache(&self.project, &self.name);
        }
        // Seed copies may still require a vanished bridge even for CLI setup steps.
        super::php_bridge::clean_shared(&self.project, &self.name)?;
        if self.runtime.is_some() {
            let (inner_copy_ms, root_copy_ms, runtime_ms) = self.copy_ms;
            tracing::info!(container = %self.name, from_replica = self.is_replica_copy(),
                inner_copy_ms, root_copy_ms, runtime_ms, scrub_ms, rebind_ms, unshift_start_ms,
                systemd_ms, post_boot_ms = elapsed_ms(), "container ready");
        }
        Ok(())
    }

    fn address(&mut self) -> Result<String, ActionError> {
        let address = address(&self.project, &self.name)?;
        let t = Instant::now();
        crate::executor::roles::egress::owners::refresh_instance(
            &self.ctx.roles,
            &self.project,
            &self.name,
        );
        tracing::info!(owner_ms = t.elapsed().as_millis(), "address refreshed");
        Ok(address)
    }

    fn pin_address(&mut self, address: &str) -> Result<(), ActionError> {
        Ok(super::pin_address(&self.project, &self.name, address)?)
    }

    fn start_conn(&mut self) -> Result<Value, ActionError> {
        let conn = self
            .conn
            .as_ref()
            .ok_or("the create names no Conn Server")?;
        let source = self.source.as_ref().map(|s| s.instance_id);
        Ok(super::conn::start(
            self.ctx,
            &self.project,
            &self.name,
            self.id,
            source,
            conn,
        )?)
    }

    fn own_access(&mut self) -> Result<Value, ActionError> {
        let reached = super::attach::converge(
            &self.ctx.roles,
            self.id,
            &self.project,
            &self.name,
            &super::attach::Access::default(),
        )?;
        Ok(json!({"acl": reached.acl, "hosts": reached.hosts}))
    }

    fn checkout_mark(&mut self) -> Result<Option<String>, ActionError> {
        let path = format!("/var/lib/{}/workspace-checkout", self.ctx.roles.prefix);
        let Some(text) = pull_file(&self.project, &self.name, &path)? else {
            return Ok(None);
        };
        let mark: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        // A copy holds its seed's mark, which names the default.
        Ok((mark["instance_id"].as_u64() == Some(self.id))
            .then(|| mark["commit"].as_str().map(str::to_owned))
            .flatten())
    }

    fn first_checkout(&mut self) -> Result<(String, String), ActionError> {
        let branch = match &self.branch {
            Some(b) => b.clone(),
            None => remote_head(&self.url, self.token.as_deref())?,
        };
        // An adopted seed's workspace holds its old checkout, which moves to the branch as a copy's does.
        let fresh = self.source.is_none() && self.seed_archive.is_none() && self.adopt.is_none();
        let start = match self.prefetched.take() {
            Some(handle) => handle
                .join()
                .map_err(|_| ActionError::from("mirror fetch thread panicked"))??,
            None => fetch_start(
                &self.mirror,
                &self.url,
                &branch,
                self.source.is_none(),
                self.base_branch.as_deref(),
                self.token.as_deref(),
            )?,
        };
        if let Some(wanted) = &self.build_commit
            && !mirror_has_first_parent(&self.mirror, &branch, wanted)?
        {
            return Err(ActionError::coded(
                "deployment.commit_not_on_branch",
                "The native build commit is not on the default branch's first-parent chain.",
            ));
        }
        let checkout = || {
            checkout(
                &self.project,
                &self.name,
                &self.mirror,
                &branch,
                start.as_ref(),
                fresh,
                self.build_commit.as_deref(),
            )
        };
        // The NIC write is done. GitHub changes devices again after checkout.
        // Join even on failure. A resumed create still converges both in start_conn.
        let commit = if !fresh && let Some(conn) = &self.conn {
            let (project, name) = (&self.project, &self.name);
            // UDP should already be present. Recheck it before adding TCP.
            join_proxy(|| super::conn::publish(project, name, conn), checkout)?
        } else {
            checkout()?
        };
        mark_checkout(&self.ctx.roles, &self.project, &self.name, self.id, &commit)?;
        self.branch = Some(branch.clone());
        Ok((branch, commit))
    }

    fn configure_github(&mut self) -> Result<(), ActionError> {
        Ok(super::github::converge(
            &self.ctx.roles.prefix,
            &self.project,
            &self.name,
            &self.url,
        )?)
    }

    fn write_env(&mut self) -> Result<Value, ActionError> {
        let env = self.environment.as_ref().ok_or("no environment to write")?;
        if let Some(dev_env) = &self.dev_env {
            super::dev_env::apply(
                &self.ctx.roles.prefix,
                &mut super::dev_env::Incus {
                    project: &self.project,
                    name: &self.name,
                },
                dev_env,
            )?;
        }
        Ok(write_env(
            &self.project,
            &self.name,
            &self.application,
            env,
            self.source.is_none(),
        )?)
    }

    fn set_up_mail(&mut self) -> Result<Value, ActionError> {
        // Nothing runs yet on a first create; a resumed one restarts its units in the start phase.
        let choice = super::mail_target::choose(&self.ctx.roles, self.mail_target)?;
        let proxy = super::mail_target::connect_new(
            &self.ctx.roles,
            &self.project,
            &self.name,
            self.id,
            choice,
        )?;
        let (mailer, _) = project_mailer(
            &self.project,
            &self.name,
            &self.application,
            self.mail,
            &proxy,
        )?;
        Ok(json!({"proxy": proxy, "mailer": mailer}))
    }

    fn attach(&mut self) -> Result<Value, ActionError> {
        let a = self
            .attachments
            .as_ref()
            .ok_or("the Instance has no attachments")?;
        let out = super::attach::apply(&self.ctx.roles, self.id, &self.name, &self.application, a)?;
        if let Some((bytes, owner)) = self.config_cache.take() {
            incus::push_file(
                &self.project,
                &self.name,
                &self.config_cache_path(),
                owner.uid,
                owner.gid,
                &owner.mode,
                &bytes,
            )?;
        }
        Ok(out)
    }

    fn detach(&mut self) -> Result<(), ActionError> {
        let a = self
            .attachments
            .as_ref()
            .ok_or("the Instance has no attachments")?;
        super::attach::withdraw(&self.ctx.roles, self.id, &self.name, &self.application, a)?;
        let cache = self.config_cache_path();
        if let Some(held) = incus::pull_file(&self.project, &self.name, &cache)? {
            exec(&self.project, &self.name, 30, &["rm", "-f", "--", &cache])?;
            self.config_cache = Some(held);
        }
        Ok(())
    }

    fn fetch(&mut self, wanted: Option<&str>) -> Result<String, ActionError> {
        let branch = self.branch()?.to_owned();
        let head = fetch(
            &self.mirror,
            &self.url,
            &branch,
            true,
            self.token.as_deref(),
        )
        .map_err(|e| ActionError::coded("instance.container_fetch_failed", format_args!("{e}")))?
        .ok_or_else(|| format!("the origin has no branch {branch}"))?;
        if let Some(wanted) = wanted
            && !mirror_has_first_parent(&self.mirror, &branch, wanted)?
        {
            return Err(ActionError::coded(
                "deployment.commit_not_on_branch",
                format_args!("{wanted} is not on {branch}'s first-parent chain"),
            ));
        }
        let commit = wanted.unwrap_or(&head);
        // Either the fetched tip itself or a verified first parent. A create never runs this fetch.
        self.tool_commit =
            (self.nested.is_some() && branch == super::fleet::BRANCH).then(|| commit.to_owned());
        Ok(commit.to_owned())
    }

    fn workspace(&mut self) -> Result<Workspace, ActionError> {
        let worktree = self.worktree_state()?;
        self.deploy_origin.check_untracked(worktree.untracked)?;
        Ok(worktree.workspace)
    }

    fn relation(&mut self, head: &str, commit: &str) -> Result<Relation, ActionError> {
        mirror_relation(&self.mirror, head, commit)
    }

    fn deploy_checkout(&mut self, commit: &str) -> Result<Value, ActionError> {
        let branch = self.branch()?.to_owned();
        let head = self.workspace()?.head;
        // Only what the workspace lacks travels (Orbit's bundle prerequisite).
        let refname = format!("refs/heads/{branch}");
        let remote = format!("refs/remotes/origin/{branch}");
        let tag = unique_bundle_tag();
        let bundle = format!("/tmp/{}-{tag}.bundle", self.name);
        let guest_bundle = format!("/tmp/workspace-{tag}.bundle");
        let system = orbit_git::NodeSystem::new();
        let at = git_at(&self.project, &self.name)?;
        let made = orbit_git::bundle_ensure(
            &system,
            &orbit_git::BundleInput::new(&self.mirror, &refname, &bundle)
                .map_err(git_error)?
                .excluding(head.into_iter().collect::<Vec<_>>())
                .map_err(git_error)?,
        )
        .map_err(git_error);
        let pushed = made.and_then(|_| {
            incus::push_node_file(
                &self.project,
                &self.name,
                &bundle,
                &guest_bundle,
                (AGENT_UID, AGENT_UID, "0600"),
            )
        });
        let _ = std::fs::remove_file(&bundle);
        pushed?;
        let fetched = orbit_git::fetch(
            &system,
            &orbit_git::FetchInput::bundle(
                WORKSPACE,
                &guest_bundle,
                &refname,
                &remote,
                Some(at.clone()),
            )
            .map_err(git_error)?,
        )
        .map_err(git_error);
        incus::remove_file(&self.project, &self.name, &guest_bundle)?;
        fetched?;
        // Check out and clean through `orbit_git` under the work-tree flock with revision and dirty checks.
        let lock_file = checkout_lock_path(&self.ctx.roles, self.id);
        let target = WorktreeTarget {
            worktree: WORKSPACE,
            lock_file: &lock_file,
            lock_wait_ms: LOCK_WAIT_MS,
            at: Some(at),
        };
        let removed = checkout_worktree(&system, &target, &branch, commit, self.deploy_origin)?;
        // A bounded geometric repack keeps the pack count low; `orbit_git` has no repack primitive, and it never fails the deploy.
        let _ = as_agent(
            &self.project,
            &self.name,
            WORKSPACE,
            40,
            &[],
            &[
                "find",
                ".git/objects/pack",
                "-maxdepth",
                "1",
                "-type",
                "f",
                "(",
                "-name",
                "tmp_pack_*",
                "-o",
                "-name",
                "tmp_idx_*",
                "-o",
                "-name",
                "tmp_rev_*",
                ")",
                "-mmin",
                "+60",
                "-delete",
            ],
        );
        let mut repack = vec![
            "timeout".to_owned(),
            "30".to_owned(),
            "/usr/bin/env".to_owned(),
            "-i".to_owned(),
        ];
        repack.extend(orbit_git::HardenedGit::env_assignments());
        repack.extend(orbit_git::HardenedGit::argv(
            &["maintenance.auto=false", "gc.auto=0"],
            &["repack", "-d", "-q", "--geometric=2"],
        ));
        let repack: Vec<&str> = repack.iter().map(String::as_str).collect();
        let repack = as_agent(&self.project, &self.name, WORKSPACE, 40, &[], &repack).err();
        mark_checkout(&self.ctx.roles, &self.project, &self.name, self.id, commit)?;
        Ok(
            json!({"removed_count": removed, "repack": repack.map_or_else(|| "ok".to_owned(), |e| format!("failed: {e}"))}),
        )
    }

    fn input_ids(&mut self, paths: &[String]) -> Result<Vec<Option<String>>, ActionError> {
        Ok(orbit_git::head_objects(
            &orbit_git::NodeSystem::new(),
            WORKSPACE,
            paths,
            &git_at(&self.project, &self.name)?,
        )
        .map_err(git_error)?)
    }

    fn step_record(&mut self, name: &str) -> Result<Option<String>, ActionError> {
        let path = format!("{STEP_RECORDS}/{name}");
        Ok(pull_file(&self.project, &self.name, &path)?.map(|d| d.trim().to_owned()))
    }

    fn set_step_record(
        &mut self,
        name: &str,
        digest: Option<&str>,
        keep: &[String],
    ) -> Result<(), ActionError> {
        if !self.step_records_pruned {
            let listed = exec(
                &self.project,
                &self.name,
                30,
                &[
                    "find",
                    STEP_RECORDS,
                    "-maxdepth",
                    "1",
                    "-type",
                    "f",
                    "-printf",
                    "%f\\n",
                ],
            )
            .unwrap_or_default();
            // A record of a step that is gone could match again later by chance.
            for stale in listed.lines().filter(|n| !keep.iter().any(|k| k == n)) {
                incus::remove_file(
                    &self.project,
                    &self.name,
                    &format!("{STEP_RECORDS}/{stale}"),
                )?;
            }
            self.step_records_pruned = true;
        }
        let path = format!("{STEP_RECORDS}/{name}");
        match digest {
            Some(d) => Ok(push_file(
                &self.project,
                &self.name,
                &path,
                0,
                0,
                "0644",
                format!("{d}\n").as_bytes(),
            )?),
            None => Ok(incus::remove_file(&self.project, &self.name, &path)?),
        }
    }

    fn run_step(&mut self, step: &Step) -> Result<(), StepFailure> {
        let pkg_cache = super::dev_pkg_cache(
            &self.ctx.roles,
            &orbit_incus::Local::default(),
            &self.project,
        )
        .map_err(StepFailure::Execution)?;
        StepCommand {
            id: self.id,
            instance_name: Some(&self.instance_name),
            application: &self.application,
            dev_env: Some(&self.ctx.roles.prefix),
            pkg_cache,
            log: Some(super::step_command::log_path(
                &self.ctx.roles.prefix,
                &step.name,
            )),
        }
        .run(
            &self.project,
            &self.name,
            step.timeout_seconds,
            &step.command,
        )
    }

    fn install_processes(&mut self) -> Result<Value, ActionError> {
        crate::executor::processes::install_instance_definitions_action(
            self.ctx,
            &json!({"instance_id": self.id, "processes": self.process_params(false)}),
        )
    }

    fn start_units(&mut self) -> Result<Value, ActionError> {
        let s = &self.ctx.roles;
        let (project, name) = (&self.project, &self.name);
        let rt = super::runtime(project, name)?;
        let path = instances::path_for(s, &rt);
        let php_bin = instances::web_bin(s, &rt);
        let n = Names {
            prefix: &s.prefix,
            path: &path,
            php_bin: &php_bin,
        };
        let mut units = Vec::new();
        let (web_unit, web_unit_changed, web_port) = if let Some(web) = &self.web {
            let proxy = bridge_gateway(s)?;
            incus::push_file_changed(
                project,
                name,
                &n.web_config(),
                0,
                0,
                "0644",
                render::web_config(web, &proxy, render::Mode::Development)?.as_bytes(),
            )?;
            let unit = n.web_unit();
            let changed = incus::push_file_changed(
                project,
                name,
                &format!("/etc/systemd/system/{unit}"),
                0,
                0,
                "0644",
                render::web_unit(&n, web).as_bytes(),
            )?;
            units.push(unit.clone());
            (unit, changed, render::WEB_PORT)
        } else {
            (String::new(), false, 0)
        };

        let mut processes = Vec::new();
        let mut process_units = Vec::new();
        for p in self
            .processes
            .iter()
            .filter(|p| p["start"].as_bool() == Some(true))
        {
            let process_id = p["process_id"]
                .as_u64()
                .ok_or_else(|| ActionError::from("process.invalid: process_id is missing"))?;
            let pname = p["name"]
                .as_str()
                .ok_or_else(|| ActionError::from("process.invalid: name is missing"))?;
            let unit = crate::executor::processes::unit::unit_name(&s.prefix, process_id, pname)?;
            let unit_path = format!("/etc/systemd/system/{unit}");
            match pull_file(project, name, &unit_path)? {
                None => {
                    return Err(ActionError::coded(
                        "process.not_found",
                        format_args!("the Process {unit} has no unit"),
                    ));
                }
                Some(text) if !crate::executor::processes::unit::marked(&text, process_id) => {
                    return Err(ActionError::coded(
                        "process.name_collision",
                        format_args!("unit {unit_path} is not the Process's own"),
                    ));
                }
                Some(_) => {}
            }
            units.push(unit.clone());
            process_units.push(unit.clone());
            processes.push(json!({"process_id": process_id, "unit": unit, "state": "active"}));
        }

        if !units.is_empty() {
            let script = r#"
set -eu
web_unit=$1 web_changed=$2 web_port=$3
shift 3
if [ $# -gt 0 ]; then
    systemctl enable --no-reload --quiet -- "$@"
    systemctl start --no-block -- "$@"
fi
if [ -n "$web_unit" ]; then
    if [ "$web_changed" = 1 ]; then
        systemctl daemon-reload
    else
        load_state=$(systemctl show --property=LoadState --value -- "$web_unit" 2>/dev/null || true)
        if [ "$load_state" != loaded ]; then
            systemctl daemon-reload
        fi
    fi
    systemctl enable --no-reload --quiet -- "$web_unit"
    # Blocking restart ensures a redeploy never passes readiness against the old web process.
    systemctl restart -- "$web_unit"
    set -- "$web_unit" "$@"
fi
ok=0
for i in $(seq 1 600); do
    all=1
    for u in "$@"; do
        if ! systemctl is-active --quiet -- "$u"; then
            all=0
            break
        fi
    done
    if [ "$all" -eq 1 ]; then
        ok=1
        break
    fi
    sleep 0.05
done
if [ "$ok" -ne 1 ]; then
    for u in "$@"; do
        if ! systemctl is-active --quiet -- "$u"; then
            printf '%s did not become active within 30s\n' "$u" >&2
            exit 1
        fi
    done
    exit 1
fi
if [ "$web_port" -gt 0 ]; then
    port_ok=0
    for i in $(seq 1 600); do
        if (exec 3<>"/dev/tcp/127.0.0.1/$web_port") 2>/dev/null; then
            port_ok=1
            break
        fi
        sleep 0.05
    done
    if [ "$port_ok" -ne 1 ]; then
        printf 'nothing answers on port %s within 30s\n' "$web_port" >&2
        exit 1
    fi
fi
"#;
            let start = |bridge_changed: bool| {
                let changed_flag = if web_unit_changed || bridge_changed {
                    "1"
                } else {
                    "0"
                };
                let port_str = web_port.to_string();
                let mut argv = vec![
                    "bash",
                    "-c",
                    script,
                    "bash",
                    web_unit.as_str(),
                    changed_flag,
                    port_str.as_str(),
                ];
                argv.extend(process_units.iter().map(String::as_str));
                exec(project, name, 120, &argv).map(drop)
            };
            if let Some(web) = &self.web {
                super::php_bridge::start(&s.prefix, project, name, web, start)?;
            } else {
                start(false)?;
            }
        }

        self.units.clone_from(&units);
        Ok(json!({"units": units, "processes": processes}))
    }

    fn check(&mut self, commit: &str) -> Result<(), ActionError> {
        let w = self.worktree_state()?.workspace;
        if w.branch.as_deref() != self.branch.as_deref() || w.head.as_deref() != Some(commit) {
            return Err(ActionError::coded(
                "deployment.branch_changed",
                format_args!("the workspace is not at {commit}"),
            ));
        }
        wait_active(&self.project, &self.name, &self.units)
            .map_err(|e| ActionError::coded("deployment.processes_inactive", format_args!("{e}")))
    }

    fn php_index(
        &mut self,
        policy: super::phpactor::Policy,
    ) -> Result<Option<super::phpactor::Pending>, ActionError> {
        Ok(super::phpactor::index(
            &self.ctx.roles,
            &self.project,
            &self.name,
            &self.application,
            policy,
        )?)
    }

    fn php_index_seeded(&mut self, index: super::phpactor::Pending) -> Result<(), ActionError> {
        Ok(super::phpactor::seeded(&self.project, &self.name, index)?)
    }

    fn snapshots(&mut self) -> Result<Vec<String>, ActionError> {
        let start = Instant::now();
        let names = self.snapshot_inventory()?;
        if !std::mem::take(&mut self.seed.skip_preflight) {
            let elapsed = start.elapsed().as_millis();
            if self.seed.inventory.is_some() {
                self.seed.prune += elapsed;
            } else {
                self.seed.inventory = Some(elapsed);
            }
        }
        Ok(names)
    }

    fn stop_units(&mut self) -> Result<Vec<String>, ActionError> {
        let start = Instant::now();
        let pattern = format!("{}-*.service", self.ctx.roles.prefix);
        let listed = exec(
            &self.project,
            &self.name,
            30,
            &[
                "systemctl",
                "list-units",
                "--plain",
                "--no-legend",
                "--state=active",
                "--",
                &pattern,
            ],
        )?;
        let units: Vec<String> = listed
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .map(str::to_owned)
            .collect();
        if !units.is_empty() {
            let mut stop = vec!["systemctl", "stop", "--"];
            stop.extend(units.iter().map(String::as_str));
            exec(&self.project, &self.name, 120, &stop)?;
        }
        self.seed.stop_units = start.elapsed().as_millis();
        // A nested seed pair is taken with the inner guests stopped, so the inner Incus's records and its volume agree.
        if let Some(fleet) = &self.nested {
            let mut inside = super::fleet::Container {
                project: &self.project,
                name: &self.name,
            }
            .session();
            let start = Instant::now();
            match super::fleet::stop(&mut inside, fleet) {
                Ok(guests) => self.stopped_guests = guests,
                Err(e) => {
                    // No take follows: the units start again before the failure is answered.
                    return Err(match self.resume_units(&units) {
                        Ok(()) => e,
                        Err(r) => ActionError::coded(
                            e.code(),
                            format_args!("{e} Starting the units again failed too: {r}"),
                        ),
                    });
                }
            }
            self.seed.stop_guests = start.elapsed().as_millis();
        }
        Ok(units)
    }

    fn resume_units(&mut self, units: &[String]) -> Result<(), ActionError> {
        // The inner guests and the units both start again; a failure of one never keeps the other stopped.
        let start = Instant::now();
        let guests = std::mem::take(&mut self.stopped_guests);
        let fleet = super::fleet::start(
            &mut super::fleet::Container {
                project: &self.project,
                name: &self.name,
            }
            .session(),
            self.nested.as_ref().map_or("", |f| &f.hub),
            &guests.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let units = self.start_units_again(units);
        self.seed.resume = start.elapsed().as_millis();
        match (fleet, units) {
            (Ok(()), units) => units,
            (Err(f), Ok(())) => Err(f),
            (Err(f), Err(u)) => Err(ActionError::coded(
                f.code(),
                format_args!("{f} Starting the units again failed too: {u}"),
            )),
        }
    }

    fn compact_segments(&mut self) -> Result<Value, ActionError> {
        let (Some(fleet), Some(inner)) = (&self.nested, self.inner()) else {
            return Err("not a nested-fleet Instance".into());
        };
        let start = Instant::now();
        let compacted = super::fleet::compact_segments(
            &mut super::fleet::Container {
                project: &self.project,
                name: &self.name,
            }
            .session(),
            fleet,
            inner.mount().as_ref(),
        );
        self.seed.compact = start.elapsed().as_millis();
        compacted
    }

    fn trim_target(&mut self) -> Result<Value, ActionError> {
        let start = Instant::now();
        let trimmed = super::fleet::trim(
            &mut super::fleet::Container {
                project: &self.project,
                name: &self.name,
            }
            .session(),
        );
        self.seed.trim = start.elapsed().as_millis();
        trimmed
    }

    fn write_manifest(&mut self, commit: &str) -> Result<(), ActionError> {
        let started = Instant::now();
        let at = git_at(&self.project, &self.name)?;
        let clean = orbit_git::worktree_clean(&orbit_git::NodeSystem::new(), WORKSPACE, Some(&at))
            .map_err(git_error)?;
        tracing::info!(worktree_ms = started.elapsed().as_millis(), "seed worktree");
        let manifest = json!({
            "instance_id": self.id,
            "commit": commit,
            "taken_at": Utc::now(),
            "workspace_clean": clean,
        });
        Ok(push_file(
            &self.project,
            &self.name,
            &format!("/etc/{}/seed-manifest.json", self.ctx.roles.prefix),
            0,
            0,
            "0644",
            format!("{manifest}\n").as_bytes(),
        )?)
    }

    fn snapshot_create(&mut self, name: &str) -> Result<(), ActionError> {
        // A nested seed's inner half goes first; a container half an earlier run left under this name goes with it.
        if let Some(inner) = self.inner() {
            snapshot(&self.project, &self.name, name, orbit_incus::State::Absent)?;
            snapshot_inner(
                |argv| {
                    let start = Instant::now();
                    exec(&self.project, &self.name, 300, argv)?;
                    self.seed.sync = start.elapsed().as_millis();
                    Ok(())
                },
                || {
                    let start = Instant::now();
                    inner.snapshot_create(name)?;
                    self.seed.inner_snapshot = start.elapsed().as_millis();
                    Ok(())
                },
            )?;
        }
        // A seed holds none of the default's model credentials. Setup step logs live on `/run`, a tmpfs no snapshot
        // holds.
        let start = Instant::now();
        snapshot_without_secrets(&self.project, &self.name, name)?;
        self.seed.root_snapshot = start.elapsed().as_millis();
        Ok(())
    }

    fn snapshot_rename(&mut self, from: &str, to: &str) -> Result<(), ActionError> {
        let start = Instant::now();
        // Both halves of an old `to` go before either half moves, so `to` is never a pair of an old and a new half; the
        // inner half then moves first. A run cut off in between leaves no whole pair under either name, and is retaken.
        if let Some(inner) = self.inner() {
            snapshot(&self.project, &self.name, to, orbit_incus::State::Absent)?;
            inner.snapshot_rename(from, to)?;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        orbit_incus::Local::default()
            .snapshot_rename(&self.project, &self.name, from, to, deadline)
            .map_err(incus::incus_error)?;
        self.seed.promote += start.elapsed().as_millis();
        Ok(())
    }

    fn snapshot_delete(&mut self, name: &str) -> Result<(), ActionError> {
        let start = Instant::now();
        snapshot(&self.project, &self.name, name, orbit_incus::State::Absent)?;
        if let Some(inner) = self.inner() {
            inner.snapshot_delete(name)?;
        }
        if name.starts_with("seed-") {
            self.seed.prune += start.elapsed().as_millis();
        } else {
            self.seed.promote += start.elapsed().as_millis();
        }
        Ok(())
    }

    fn nested(&self) -> bool {
        self.nested.is_some()
    }

    fn check_fleet(&mut self, commit: &str) -> Result<Value, ActionError> {
        use super::fleet::{self, BRANCH, Origin, Releases};

        let nested = self.nested.as_ref().ok_or("not a nested-fleet Instance")?;
        let records = fleet::Records::of(&self.ctx.roles.prefix);
        let container = fleet::Container {
            project: &self.project,
            name: &self.name,
        };
        if let Some(seed) = self.seed_fleet()? {
            return fleet::prove_seed(&mut container.session(), nested, seed, &records);
        }
        // Trust is main's: a commit counts as trusted only on main's first-parent chain in the node's mirror, and only
        // a trusted commit's planner and published builds are used, whatever branch the Instance is on.
        let mirror = self.mirror.clone();
        // An error stays one: only the mirror's own "no" lets a commit count as off main and build its binaries.
        let on_main = move |c: &str| mirror_on_branch(&mirror, BRANCH, c);
        // The agent reads the published builds itself with the order's read token, which never enters the container.
        let mut github = fleet::published_builds(&self.url, self.token.as_deref())?;
        let origin = Origin {
            tools: fleet::Tools::for_deploy(
                &self.url,
                &self.mirror,
                self.tool_commit.as_deref(),
                commit,
            )?,
            on_main: Box::new(on_main),
            releases: github.as_mut().map(|g| g as &mut dyn Releases),
        };
        // A default's inner volume follows the fleet's size before the phase reads its free space and before the seed.
        let grown = match (&self.source, self.inner()) {
            (None, Some(inner)) => inner.grow(nested)?,
            _ => None,
        };
        let mut proved =
            fleet::converge(&mut container.session(), nested, commit, &records, origin)?;
        if let Some((from, size)) = grown {
            proved["inner_volume"] = json!({"grown_from": from, "size": size});
        }
        Ok(proved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Barrier, Mutex};
    use std::time::Duration;

    #[test]
    fn proxy_failure_prevents_completion_and_a_failed_checkout_joins_the_proxy() {
        let proxy = super::join_proxy(|| Err("port in use".into()), || Ok(()));
        assert_eq!(proxy.unwrap_err(), "port in use");
        let done = std::sync::atomic::AtomicBool::new(false);
        let work = super::join_proxy(
            || {
                done.store(true, std::sync::atomic::Ordering::Release);
                Ok(())
            },
            || Err::<(), _>("checkout failed".into()),
        );
        assert!(done.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(work.unwrap_err(), "checkout failed");
    }

    #[test]
    fn replica_publishes_selected_runtime_only_at_rebind() {
        check_create_runtime(true, false);
    }

    #[test]
    fn local_seed_publishes_selected_runtime_at_creation() {
        check_create_runtime(false, false);
    }

    #[test]
    fn replica_retry_after_scrub_failure_publishes_recorded_runtime() {
        check_create_runtime(true, true);
    }

    fn check_create_runtime(replica: bool, retry: bool) {
        use crate::executor::roles::egress;
        use orbit_proto::replica::{Identity, Verified};

        const TOOLSET: instances::Toolset = instances::Toolset::Development { sccache: true };

        let ctx = crate::executor::tests::ctx();
        let s = &ctx.roles;
        let selection = instances::Selection {
            php: Some("8.5".into()),
            bun: Some("1.4".into()),
        };
        let request = || {
            let mut m = Container::new(&ctx, 42, "copy".into(), String::new()).unwrap();
            m.source = Some(Source {
                instance_id: 1,
                snapshot: "seed".into(),
                replica: replica.then(|| Verified {
                    generation: uuid::Uuid::nil(),
                    identity: Identity {
                        container: "a".repeat(64),
                        inner: None,
                    },
                }),
            });
            m.runtime = Some(selection.clone());
            // As a task's create: a restricted clone gets the same environment as any development container.
            m.agent_home_files = Some(Vec::new());
            m
        };
        let gateway = "10.20.0.1";
        let render = |sel: &instances::Selection| {
            instances::node_bound_files(
                s,
                &instances::Runtime::Selected(sel.clone()),
                &egress::origin(gateway),
                true,
                TOOLSET,
            )
        };
        let expected = render(&selection);
        let mut config = None;
        let mut writes = Vec::new();
        let mut m = request();
        m.record_create_runtime(
            |sel| {
                assert!(
                    config
                        .replace(instances::selection_config(s, sel))
                        .is_none()
                );
                Ok(false)
            },
            |sel, running| {
                assert!(!running);
                writes.extend(render(sel));
                Ok(true)
            },
        )
        .unwrap();
        assert!(expected.iter().any(|(path, content)| {
            path.contains("/systemd/") && content.contains(" RUSTC_WRAPPER=")
        }));
        let recorded = instances::Runtime::of(&config.unwrap());
        assert_eq!(recorded, instances::Runtime::Selected(selection.clone()));
        if !replica {
            assert_eq!(writes, expected);
            return;
        }
        assert!(writes.is_empty());
        if retry {
            // Scrub failed before rewrite. A new machine finds the container and skips make_container.
            m = request();
        }
        m.rebind_before_start(true, || {
            let files =
                super::super::rebind::files(s, &recorded, gateway, None, None, true, TOOLSET)?;
            writes.extend(
                files
                    .into_iter()
                    .filter(|f| f.only_over.is_none())
                    .map(|f| (f.path, f.content)),
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(writes, expected);
    }

    #[test]
    fn only_a_shared_project_instance_on_a_real_node_prepares_the_package_cache() {
        let ctx = crate::executor::tests::ctx();
        // As a standalone `instance.setup` or `instance.source_read` builds it: no fleet named, so `nested` stays empty.
        let mut m = Container::new(&ctx, 42, "default".into(), String::new()).unwrap();
        assert!(m.nested.is_none());
        assert_eq!(m.project, super::super::project(&ctx.roles));
        assert!(m.shares_pkg_cache_on(false));
        assert!(!m.shares_pkg_cache_on(true), "a node in a container");
        // `project_of` found the container in the nested project, whose profile has no cache volume.
        m.project = super::super::nested_project(&ctx.roles);
        assert!(m.nested.is_none());
        assert!(!m.shares_pkg_cache_on(false));
        assert!(!m.shares_pkg_cache_on(true));
        // Nor does any other project, such as the production one.
        m.project = instances::project(
            &ctx.roles,
            crate::executor::roles::runtime::Flavor::Production,
        );
        assert!(!m.shares_pkg_cache_on(false));
    }

    #[test]
    fn create_order_accepts_additive_nested_fields() {
        let params = json!({
            "instance_id": 3,
            "instance_name": "default",
            "repository_url": "https://example.com/shop",
            "application": "/srv/workspace",
            "environment": {
                "content": "",
                "merge": {
                    "own": [], "drop": [], "guard": [], "extra": true,
                    "hosts": {"from": [], "extra": true},
                },
            },
            "steps": [{"name": "setup", "command": "true", "timeout_seconds": 30, "extra": true}],
            "web": {"application": "/srv/workspace", "extra": true},
            "attachments": {
                "environment": [{"key": "DB_HOST", "value": "10.0.0.1", "extra": true}],
                "extra": true,
                "access": {
                    "endpoints": [{"address": "10.0.0.1", "port": 443, "extra": true}],
                    "hosts": [{"address": "10.0.0.1", "name": "reverb.orbit", "extra": true}],
                    "extra": true,
                },
            },
            "conn": {"listen": "10.0.0.7", "port": 8081, "label": "default.shop", "title": "Shop"},
        });
        let order: CreateParams = parse(&params).unwrap();
        assert_eq!(order.steps[0].name, "setup");
        order.attachments.unwrap().check().unwrap();
    }

    fn run_git(at: &Path, args: &[&str]) -> String {
        let out = Command::new("/usr/bin/git")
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
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf-8")
            .trim()
            .to_owned()
    }

    /// A real-git Machine backed by a bare node mirror and a local work tree, using the exact
    /// `orbit_git` helpers (`mirror_has_first_parent`, `mirror_relation`, `read_worktree`,
    /// `checkout_worktree`) that `Container` calls.
    struct GitMachine {
        mirror: String,
        worktree: String,
        checkout_lock: String,
        branch: String,
        snapshots: Arc<Mutex<Vec<String>>>,
        on_checkout: Option<Box<dyn FnMut() + Send>>,
    }

    impl Machine for GitMachine {
        fn container_exists(&mut self) -> Result<bool, ActionError> {
            Ok(true)
        }
        fn make_container(&mut self) -> Result<String, ActionError> {
            Ok("image".into())
        }
        fn start_container(&mut self) -> Result<(), ActionError> {
            Ok(())
        }
        fn address(&mut self) -> Result<String, ActionError> {
            Ok("10.0.0.2".into())
        }
        fn pin_address(&mut self, _: &str) -> Result<(), ActionError> {
            Ok(())
        }
        fn start_conn(&mut self) -> Result<Value, ActionError> {
            Ok(json!({}))
        }
        fn own_access(&mut self) -> Result<Value, ActionError> {
            Ok(json!({}))
        }
        fn checkout_mark(&mut self) -> Result<Option<String>, ActionError> {
            Ok(self.workspace()?.head)
        }
        fn first_checkout(&mut self) -> Result<(String, String), ActionError> {
            unreachable!("deploy tests use an already-checked-out work tree")
        }
        fn configure_github(&mut self) -> Result<(), ActionError> {
            Ok(())
        }
        fn write_env(&mut self) -> Result<Value, ActionError> {
            Ok(json!({}))
        }
        fn set_up_mail(&mut self) -> Result<Value, ActionError> {
            Ok(json!({}))
        }
        fn attach(&mut self) -> Result<Value, ActionError> {
            unreachable!("deploy tests attach nothing")
        }
        fn detach(&mut self) -> Result<(), ActionError> {
            unreachable!("deploy tests attach nothing")
        }
        fn fetch(&mut self, wanted: Option<&str>) -> Result<String, ActionError> {
            let Some(wanted) = wanted else {
                let refname = format!("refs/heads/{}", self.branch);
                let history = orbit_git::history_read(
                    &orbit_git::NodeSystem::new(),
                    &orbit_git::HistoryInput::new(
                        &self.mirror,
                        vec![orbit_git::HistoryQuery::Ref(refname.to_string())],
                    )
                    .map_err(git_error)?,
                )
                .map_err(git_error)?;
                return match history.answers.as_slice() {
                    [Answer::Commit(Some(commit))] => Ok(commit.clone()),
                    other => Err(format!("missing mirror ref: {other:?}").into()),
                };
            };
            if !mirror_has_first_parent(&self.mirror, &self.branch, wanted)? {
                return Err(format!(
                    "deployment.commit_not_on_branch: {wanted} is not on {}'s first-parent chain",
                    self.branch
                )
                .into());
            }
            Ok(wanted.to_owned())
        }
        fn workspace(&mut self) -> Result<Workspace, ActionError> {
            Ok(read_worktree(&orbit_git::NodeSystem::new(), &self.worktree, None)?.workspace)
        }
        fn relation(&mut self, head: &str, commit: &str) -> Result<Relation, ActionError> {
            mirror_relation(&self.mirror, head, commit)
        }
        fn deploy_checkout(&mut self, commit: &str) -> Result<Value, ActionError> {
            if let Some(hook) = &mut self.on_checkout {
                hook();
            }
            let head = self.workspace()?.head;
            let refname = format!("refs/heads/{}", self.branch);
            let remote = format!("refs/remotes/origin/{}", self.branch);
            let bundle_dir = PathBuf::from(&self.checkout_lock)
                .parent()
                .expect("lock parent")
                .join(format!("bundle-{}.bundle", unique_bundle_tag()));
            let bundle = bundle_dir.to_string_lossy().into_owned();
            let system = orbit_git::NodeSystem::new();
            orbit_git::bundle_ensure(
                &system,
                &orbit_git::BundleInput::new(&self.mirror, &refname, &bundle)
                    .map_err(git_error)?
                    .excluding(head.into_iter().collect::<Vec<_>>())
                    .map_err(git_error)?,
            )
            .map_err(git_error)?;
            let fetched = orbit_git::fetch(
                &system,
                &orbit_git::FetchInput::bundle(&self.worktree, &bundle, &refname, &remote, None)
                    .map_err(git_error)?,
            )
            .map_err(git_error);
            let _ = std::fs::remove_file(&bundle);
            fetched?;
            let target = WorktreeTarget {
                worktree: &self.worktree,
                lock_file: &self.checkout_lock,
                lock_wait_ms: LOCK_WAIT_MS,
                at: None,
            };
            let removed =
                checkout_worktree(&system, &target, &self.branch, commit, DeployOrigin::Manual)?;
            Ok(json!({"removed_count": removed, "repack": "ok"}))
        }
        fn input_ids(&mut self, paths: &[String]) -> Result<Vec<Option<String>>, ActionError> {
            Ok(vec![None; paths.len()])
        }
        fn step_record(&mut self, _name: &str) -> Result<Option<String>, ActionError> {
            Ok(None)
        }
        fn set_step_record(
            &mut self,
            _name: &str,
            _digest: Option<&str>,
            _keep: &[String],
        ) -> Result<(), ActionError> {
            Ok(())
        }
        fn run_step(&mut self, _step: &Step) -> Result<(), StepFailure> {
            Ok(())
        }
        fn install_processes(&mut self) -> Result<Value, ActionError> {
            Ok(json!({"installed": []}))
        }
        fn start_units(&mut self) -> Result<Value, ActionError> {
            Ok(json!({"units": [], "processes": []}))
        }
        fn check(&mut self, commit: &str) -> Result<(), ActionError> {
            let w = self.workspace()?;
            if w.branch.as_deref() != Some(self.branch.as_str())
                || w.head.as_deref() != Some(commit)
            {
                return Err(
                    format!("deployment.branch_changed: the workspace is not at {commit}").into(),
                );
            }
            Ok(())
        }
        fn php_index(
            &mut self,
            _policy: super::super::phpactor::Policy,
        ) -> Result<Option<super::super::phpactor::Pending>, ActionError> {
            panic!("the Git pipeline fixture has no Phpactor runtime")
        }
        fn php_index_seeded(
            &mut self,
            _index: super::super::phpactor::Pending,
        ) -> Result<(), ActionError> {
            panic!("the Git pipeline fixture has no Phpactor runtime")
        }
        fn snapshots(&mut self) -> Result<Vec<String>, ActionError> {
            Ok(self.snapshots.lock().expect("snapshots").clone())
        }
        fn stop_units(&mut self) -> Result<Vec<String>, ActionError> {
            Ok(Vec::new())
        }
        fn resume_units(&mut self, _units: &[String]) -> Result<(), ActionError> {
            Ok(())
        }
        fn compact_segments(&mut self) -> Result<Value, ActionError> {
            unreachable!("deploy tests nest no fleet")
        }
        fn trim_target(&mut self) -> Result<Value, ActionError> {
            unreachable!("deploy tests nest no fleet")
        }
        fn write_manifest(&mut self, _commit: &str) -> Result<(), ActionError> {
            let state = read_worktree(&orbit_git::NodeSystem::new(), &self.worktree, None)?;
            assert!(!state.workspace.dirty && state.untracked == 0);
            Ok(())
        }
        fn snapshot_create(&mut self, name: &str) -> Result<(), ActionError> {
            self.snapshots
                .lock()
                .expect("snapshots")
                .push(name.to_owned());
            Ok(())
        }
        fn snapshot_rename(&mut self, from: &str, to: &str) -> Result<(), ActionError> {
            let mut snaps = self.snapshots.lock().expect("snapshots");
            let pos = snaps
                .iter()
                .position(|n| n == from)
                .ok_or("no such snapshot")?;
            snaps[pos] = to.to_owned();
            Ok(())
        }
        fn snapshot_delete(&mut self, name: &str) -> Result<(), ActionError> {
            self.snapshots
                .lock()
                .expect("snapshots")
                .retain(|n| n != name);
            Ok(())
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        mirror: String,
        worktree: String,
        checkout_lock: String,
        c1: String,
        c2: String,
        c3: String,
        side: String,
    }

    fn git_fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("scratch");
        let origin = dir.path().join("origin");
        let work = dir.path().join("workspace");
        let mirror = dir.path().join("mirror.git");
        std::fs::create_dir(&origin).expect("origin");
        run_git(&origin, &["init", "--quiet", "-b", "main"]);
        std::fs::write(origin.join("app.txt"), "v1\n").expect("v1");
        run_git(&origin, &["add", "app.txt"]);
        run_git(&origin, &["commit", "--quiet", "-m", "v1"]);
        let c1 = run_git(&origin, &["rev-parse", "HEAD"]);

        // Clone work tree at c1 (simulating the initial create).
        run_git(
            dir.path(),
            &[
                "clone",
                "--quiet",
                origin.to_str().expect("utf-8"),
                work.to_str().expect("utf-8"),
            ],
        );

        // Add side commit merged as second parent, then linear c2 and c3 on main.
        run_git(&origin, &["checkout", "--quiet", "-b", "side"]);
        std::fs::write(origin.join("side.txt"), "side\n").expect("side");
        run_git(&origin, &["add", "side.txt"]);
        run_git(&origin, &["commit", "--quiet", "-m", "side"]);
        let side = run_git(&origin, &["rev-parse", "HEAD"]);

        run_git(&origin, &["checkout", "--quiet", "main"]);
        std::fs::write(origin.join("app.txt"), "v2\n").expect("v2");
        run_git(&origin, &["add", "app.txt"]);
        run_git(&origin, &["commit", "--quiet", "-m", "v2"]);
        let c2 = run_git(&origin, &["rev-parse", "HEAD"]);

        run_git(
            &origin,
            &["merge", "--quiet", "--no-ff", "-m", "merge side", "side"],
        );
        std::fs::write(origin.join("app.txt"), "v3\n").expect("v3");
        run_git(&origin, &["add", "app.txt"]);
        run_git(&origin, &["commit", "--quiet", "-m", "v3"]);
        let c3 = run_git(&origin, &["rev-parse", "HEAD"]);

        // Bare mirror holds all of origin's refs/heads/main.
        run_git(
            dir.path(),
            &[
                "clone",
                "--quiet",
                "--bare",
                origin.to_str().expect("utf-8"),
                mirror.to_str().expect("utf-8"),
            ],
        );

        Fixture {
            checkout_lock: dir
                .path()
                .join("instance-1.checkout.lock")
                .display()
                .to_string(),
            mirror: mirror.display().to_string(),
            worktree: work.display().to_string(),
            _dir: dir,
            c1,
            c2,
            c3,
            side,
        }
    }

    #[test]
    fn automatic_dev_checkout_preserves_untracked_files() {
        let fx = git_fixture();
        let work = PathBuf::from(&fx.worktree);
        let untracked = work.join("local-notes.txt");
        std::fs::write(&untracked, "keep my edits\n").expect("write local notes");
        let target = WorktreeTarget {
            worktree: &fx.worktree,
            lock_file: &fx.checkout_lock,
            lock_wait_ms: LOCK_WAIT_MS,
            at: None,
        };
        let system = orbit_git::NodeSystem::new();
        let refused = checkout_worktree(&system, &target, "main", &fx.c2, DeployOrigin::Auto)
            .expect_err("automatic checkout must refuse untracked files");
        assert_eq!(refused.code(), "deployment.checkout_dirty");
        assert_eq!(
            std::fs::read_to_string(&untracked).unwrap(),
            "keep my edits\n"
        );
        assert_eq!(run_git(&work, &["rev-parse", "HEAD"]), fx.c1);
    }

    #[test]
    fn dirty_worktree_refuses_deploy_with_orbits_code_and_clean_preserves_env() {
        let fx = git_fixture();
        let snaps = Arc::new(Mutex::new(vec![format!("seed-{}", fx.c1)]));
        let work = PathBuf::from(&fx.worktree);
        // Exclude `.env` as `write_env` does, and place an untracked stray file.
        std::fs::write(work.join(".git/info/exclude"), "/.env\n").expect("exclude");
        std::fs::write(work.join(".env"), "APP_KEY=secret\n").expect("env");
        std::fs::write(work.join("stray.txt"), "remove me\n").expect("stray");

        // Unstaged tracked change -> refused with deployment.checkout_dirty.
        std::fs::write(work.join("app.txt"), "dirty\n").expect("dirty");
        let mut m = GitMachine {
            mirror: fx.mirror.clone(),
            worktree: fx.worktree.clone(),
            checkout_lock: fx.checkout_lock.clone(),
            branch: "main".into(),
            snapshots: Arc::clone(&snaps),
            on_checkout: None,
        };
        let plan = phases::DeployPlan {
            instance_id: 1,
            branch: "main",
            commit: Some(&fx.c2),
            php_index: Default::default(),
            steps: &[],
            preserve_step_records: &[],
            attachments: false,
        };
        let err = phases::deploy(&mut m, &plan).expect_err("dirty unstaged");
        assert!(
            err.message()
                .starts_with("probe: deployment.checkout_dirty"),
            "{err}"
        );
        assert_eq!(run_git(&work, &["rev-parse", "HEAD"]), fx.c1);

        // Staged-only tracked change -> refused with deployment.checkout_dirty.
        run_git(&work, &["add", "app.txt"]);
        std::fs::write(work.join("app.txt"), "v1\n").expect("restore worktree");
        let err = phases::deploy(&mut m, &plan).expect_err("dirty staged");
        assert!(
            err.message()
                .starts_with("probe: deployment.checkout_dirty"),
            "{err}"
        );
        assert_eq!(run_git(&work, &["rev-parse", "HEAD"]), fx.c1);

        // Direct checkout_worktree also refuses dirty tree with Orbit's code.
        let target = WorktreeTarget {
            worktree: &fx.worktree,
            lock_file: &fx.checkout_lock,
            lock_wait_ms: LOCK_WAIT_MS,
            at: None,
        };
        let err = checkout_worktree(
            &orbit_git::NodeSystem::new(),
            &target,
            "main",
            &fx.c2,
            DeployOrigin::Manual,
        )
        .expect_err("checkout_worktree dirty");
        assert!(
            err.message().starts_with("deployment.checkout_dirty:"),
            "{err}"
        );

        // Restore clean tracked state: deploy succeeds, cleans stray.txt, keeps .env, verifies HEAD.
        run_git(&work, &["reset", "--quiet", "--hard", "HEAD"]);
        let out = phases::deploy(&mut m, &plan).expect("clean deploy");
        assert_eq!(out["deployed"], true);
        assert_eq!(out["commit"], fx.c2);
        assert_eq!(out["cleaned"]["removed_count"], 1);
        assert!(!work.join("stray.txt").exists(), "untracked stray cleaned");
        assert_eq!(
            std::fs::read_to_string(work.join(".env")).expect("env kept"),
            "APP_KEY=secret\n"
        );
        assert_eq!(run_git(&work, &["rev-parse", "HEAD"]), fx.c2);
        assert_eq!(
            std::fs::read_to_string(work.join("app.txt")).expect("app.txt"),
            "v2\n"
        );
    }

    #[test]
    fn two_concurrent_deploys_serialize_on_instance_lock_and_checkout_flock() {
        let fx = git_fixture();
        // Distinct Instance id reserved for this test so it never collides with instance_lock unit tests.
        const INSTANCE_ID: u64 = 901_001;
        let snaps = Arc::new(Mutex::new(vec![format!("seed-{}", fx.c1)]));
        let events: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(Barrier::new(2));

        let run = |label_enter: &'static str,
                   label_exit: &'static str,
                   commit: String,
                   mirror: String,
                   worktree: String,
                   checkout_lock_file: String,
                   snaps: Arc<Mutex<Vec<String>>>,
                   events: Arc<Mutex<Vec<&'static str>>>,
                   barrier: Arc<Barrier>,
                   is_first: bool| {
            std::thread::spawn(move || {
                if !is_first {
                    // Start thread 2 only once thread 1 is holding the per-Instance lock.
                    barrier.wait();
                }
                let _lock = crate::executor::instance_lock::hold(INSTANCE_ID);
                events.lock().expect("events").push(label_enter);
                if is_first {
                    barrier.wait();
                    std::thread::sleep(Duration::from_millis(150));
                }
                let mut m = GitMachine {
                    mirror,
                    worktree,
                    checkout_lock: checkout_lock_file,
                    branch: "main".into(),
                    snapshots: snaps,
                    on_checkout: None,
                };
                let plan = phases::DeployPlan {
                    instance_id: INSTANCE_ID,
                    branch: "main",
                    commit: Some(&commit),
                    php_index: Default::default(),
                    steps: &[],
                    preserve_step_records: &[],
                    attachments: false,
                };
                let out = phases::deploy(&mut m, &plan).expect("deploy");
                events.lock().expect("events").push(label_exit);
                out
            })
        };

        let t1 = run(
            "enter:1",
            "exit:1",
            fx.c2.clone(),
            fx.mirror.clone(),
            fx.worktree.clone(),
            fx.checkout_lock.clone(),
            Arc::clone(&snaps),
            Arc::clone(&events),
            Arc::clone(&entered),
            true,
        );
        let t2 = run(
            "enter:2",
            "exit:2",
            fx.c3.clone(),
            fx.mirror.clone(),
            fx.worktree.clone(),
            fx.checkout_lock.clone(),
            Arc::clone(&snaps),
            Arc::clone(&events),
            Arc::clone(&entered),
            false,
        );

        let out1 = t1.join().expect("thread 1");
        let out2 = t2.join().expect("thread 2");
        assert_eq!(out1["commit"], fx.c2);
        assert_eq!(out2["commit"], fx.c3);
        assert_eq!(
            *events.lock().expect("events"),
            vec!["enter:1", "exit:1", "enter:2", "exit:2"],
            "concurrent deploys must serialize without overlapping"
        );
        let final_state =
            read_worktree(&orbit_git::NodeSystem::new(), &fx.worktree, None).expect("read");
        assert_eq!(final_state.workspace.branch.as_deref(), Some("main"));
        assert_eq!(final_state.workspace.head.as_deref(), Some(fx.c3.as_str()));
        assert!(!final_state.workspace.dirty);
    }

    /// Only a new nested task copy keeps its seed's fleet, from a local seed and from a verified replica alike.
    #[test]
    fn only_a_new_nested_task_copy_keeps_its_seeds_fleet() {
        use orbit_proto::replica::{Identity, Verified};

        let fx = git_fixture();
        let ctx = crate::executor::tests::ctx();
        let task = |replica: bool| {
            let mut m = Container::new(&ctx, 42, "task-7".into(), String::new()).unwrap();
            m.mirror = fx.mirror.clone();
            m.branch = Some("task-7".into());
            m.base_branch = Some("main".into());
            m.agent_home_files = Some(Vec::new());
            m.nested = Some(
                serde_json::from_value(
                    json!({"api": "http://10.42.1.1:8080", "nodes": ["app-dev"]}),
                )
                .unwrap(),
            );
            m.source = Some(Source {
                instance_id: 1,
                snapshot: format!("seed-{}", fx.c1),
                replica: replica.then(|| Verified {
                    generation: uuid::Uuid::nil(),
                    identity: Identity {
                        container: "a".repeat(64),
                        inner: Some("b".repeat(64)),
                    },
                }),
            });
            m
        };
        for replica in [false, true] {
            assert_eq!(task(replica).seed_fleet().unwrap(), Some(fx.c1.as_str()));
        }
        type Change = fn(&mut Container<'_>);
        let changes: [(&str, Change); 4] = [
            ("a branch the origin has", |m| {
                m.branch = Some("side".into())
            }),
            ("a feature copy", |m| m.agent_home_files = None),
            ("a plain copy", |m| m.nested = None),
            ("a default", |m| m.source = None),
        ];
        for (what, change) in changes {
            let mut m = task(false);
            change(&mut m);
            assert_eq!(m.seed_fleet().unwrap(), None, "{what}");
        }
        // A mirror that cannot be read does not say that the branch is new.
        let mut unread = task(false);
        unread.mirror = format!("{}/gone.git", fx.mirror);
        let error = unread.seed_fleet().unwrap_err();
        assert_eq!(error.code(), crate::executor::instance::fleet::UNHEALTHY);
    }

    #[test]
    fn checked_out_revision_mirror_history_and_repo_guards_are_verified() {
        let fx = git_fixture();

        // First-parent check accepts c1/c2/c3 and refuses the merge's second parent (`side`).
        assert!(mirror_has_first_parent(&fx.mirror, "main", &fx.c1).expect("c1"));
        assert!(mirror_has_first_parent(&fx.mirror, "main", &fx.c2).expect("c2"));
        assert!(mirror_has_first_parent(&fx.mirror, "main", &fx.c3).expect("c3"));
        assert!(!mirror_has_first_parent(&fx.mirror, "main", &fx.side).expect("side"));

        // The fleet phase's read: the same answers, "no" for a branch the mirror does not hold, and an error (never
        // "no") for a mirror that cannot be read.
        assert_eq!(mirror_on_branch(&fx.mirror, "main", &fx.c2), Ok(true));
        assert_eq!(mirror_on_branch(&fx.mirror, "main", &fx.side), Ok(false));
        assert_eq!(mirror_on_branch(&fx.mirror, "absent", &fx.c2), Ok(false));
        let gone = format!("{}/gone.git", fx.mirror);
        let unread = mirror_on_branch(&gone, "main", &fx.c2).unwrap_err();
        assert!(unread.contains("git.repository_missing"), "{unread}");

        // Mirror ancestry relation checks.
        assert_eq!(
            mirror_relation(&fx.mirror, &fx.c1, &fx.c1).expect("at"),
            Relation::At
        );
        assert_eq!(
            mirror_relation(&fx.mirror, &fx.c1, &fx.c2).expect("behind"),
            Relation::Behind
        );
        assert_eq!(
            mirror_relation(&fx.mirror, &fx.c3, &fx.c2).expect("ahead"),
            Relation::Ahead
        );
        assert_eq!(
            mirror_relation(&fx.mirror, &fx.c2, &fx.side).expect("diverged"),
            Relation::Diverged
        );
        let unknown = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(
            mirror_relation(&fx.mirror, unknown, &fx.c2).expect("unknown"),
            Relation::Diverged
        );

        // Deploying a non-first-parent commit fails deployment.commit_not_on_branch.
        let mut m = GitMachine {
            mirror: fx.mirror.clone(),
            worktree: fx.worktree.clone(),
            checkout_lock: fx.checkout_lock.clone(),
            branch: "main".into(),
            snapshots: Arc::new(Mutex::new(vec![format!("seed-{}", fx.c1)])),
            on_checkout: None,
        };
        let err = phases::deploy(
            &mut m,
            &phases::DeployPlan {
                instance_id: 1,
                branch: "main",
                commit: Some(&fx.side),
                php_index: Default::default(),
                steps: &[],
                preserve_step_records: &[],
                attachments: false,
            },
        )
        .expect_err("side commit not on first-parent");
        assert!(
            err.message()
                .starts_with("fetch: deployment.commit_not_on_branch:"),
            "{err}"
        );

        // A repository with dangerous git config is refused by orbit_git (never allowed as raw git would).
        let work = PathBuf::from(&fx.worktree);
        run_git(&work, &["config", "diff.external", "/bin/true"]);
        let err = read_worktree(&orbit_git::NodeSystem::new(), &fx.worktree, None)
            .expect_err("dangerous config refused");
        assert!(
            err.message().starts_with("git.repository_refused:"),
            "{err}"
        );
    }

    /// Real-container proof against a throwaway Incus container (set `ORBIT_DEPLOY_PROOF_CONTAINER`,
    /// optional `ORBIT_DEPLOY_PROOF_PROJECT` defaulting to `default`): runs as the caller's own
    /// non-root user on Beast (no sudo), exercising `instance_lock`, `orbit_git::bundle_ensure`,
    /// `orbit_git::fetch` (`at`), `orbit_git::worktree_read` (`at`), `orbit_git::history_read`
    /// (mirror + `at`), `orbit_git::checkout` (`at`, `lock_file`, `lock_wait_ms`, `from_checkout`,
    /// `clean`), across dirty refusal and two deployed commits (`c1 -> c2 -> c3`).
    #[test]
    #[ignore = "requires a live throwaway Incus container via ORBIT_DEPLOY_PROOF_CONTAINER"]
    fn real_container_deploy_two_commits_proof() {
        let name = std::env::var("ORBIT_DEPLOY_PROOF_CONTAINER")
            .expect("set ORBIT_DEPLOY_PROOF_CONTAINER to a throwaway container name");
        let project =
            std::env::var("ORBIT_DEPLOY_PROOF_PROJECT").unwrap_or_else(|_| "default".into());
        let dir = tempfile::tempdir().expect("scratch");
        let origin = dir.path().join("origin");
        let mirror_path = dir.path().join("mirror.git");
        std::fs::create_dir(&origin).expect("origin");
        run_git(&origin, &["init", "--quiet", "-b", "main"]);
        std::fs::write(origin.join("app.txt"), "v1\n").expect("v1");
        run_git(&origin, &["add", "app.txt"]);
        run_git(&origin, &["commit", "--quiet", "-m", "v1"]);
        let c1 = run_git(&origin, &["rev-parse", "HEAD"]);

        let push_guest = |local: &Path, remote: &str, mode: &str| {
            let out = Command::new("/usr/bin/incus")
                .args([
                    "--project",
                    &project,
                    "file",
                    "push",
                    "--uid",
                    &AGENT_UID.to_string(),
                    "--gid",
                    &AGENT_UID.to_string(),
                    "--mode",
                    mode,
                    local.to_str().expect("utf-8"),
                    &format!("{name}{remote}"),
                ])
                .output()
                .expect("incus file push");
            assert!(
                out.status.success(),
                "incus file push {remote}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let pull_guest = |remote: &str| -> Option<String> {
            let out = Command::new("/usr/bin/incus")
                .args([
                    "--project",
                    &project,
                    "file",
                    "pull",
                    &format!("{name}{remote}"),
                    "-",
                ])
                .output()
                .expect("incus file pull");
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let delete_guest = |remote: &str| {
            let _ = Command::new("/usr/bin/incus")
                .args([
                    "--project",
                    &project,
                    "file",
                    "delete",
                    &format!("{name}{remote}"),
                ])
                .output();
        };

        // Bare mirror at c1; initialize `/srv/workspace` inside the container and check out c1 via orbit_git.
        run_git(
            dir.path(),
            &[
                "clone",
                "--quiet",
                "--bare",
                origin.to_str().expect("utf-8"),
                mirror_path.to_str().expect("utf-8"),
            ],
        );
        let mirror_str = mirror_path.display().to_string();
        let system = orbit_git::NodeSystem::new();
        let at = git_at(&project, &name).expect("Git instance");

        let _ = Command::new("/usr/bin/incus")
            .args([
                "--project",
                &project,
                "exec",
                &name,
                "--",
                "bash",
                "-ec",
                "rm -rf /srv/workspace/.git /srv/workspace/* /srv/workspace/.env /tmp/workspace*.bundle && install -d -o 2750 -g 2750 -m 0755 /srv/workspace",
            ])
            .status()
            .expect("clean workspace");
        as_agent(
            &project,
            &name,
            WORKSPACE,
            60,
            &[],
            &["git", "init", "--quiet", "--initial-branch", UNBORN],
        )
        .expect("git init");
        let init_bundle = dir.path().join("init.bundle");
        orbit_git::bundle_ensure(
            &system,
            &orbit_git::BundleInput::new(
                &mirror_str,
                "refs/heads/main",
                init_bundle.to_str().expect("UTF-8 path"),
            )
            .expect("valid Git inputs"),
        )
        .expect("init bundle");
        push_guest(&init_bundle, "/tmp/init.bundle", "0600");
        orbit_git::fetch(
            &system,
            &orbit_git::FetchInput::bundle(
                WORKSPACE,
                "/tmp/init.bundle",
                "refs/heads/main",
                "refs/remotes/origin/main",
                Some(at.clone()),
            )
            .expect("valid Git inputs"),
        )
        .expect("init fetch");
        delete_guest("/tmp/init.bundle");
        let seeded = orbit_git::checkout(
            &system,
            &orbit_git::CheckoutInput::on_branch(WORKSPACE, "main", Some(at.clone()))
                .expect("valid Git inputs")
                .starting_at("refs/remotes/origin/main")
                .expect("valid Git inputs")
                .resetting_to(&c1)
                .expect("valid Git inputs"),
        )
        .expect("init checkout");
        assert_eq!(seeded.head.as_deref(), Some(c1.as_str()));

        let excl = dir.path().join("exclude");
        std::fs::write(&excl, "/.env\n").expect("exclude");
        push_guest(&excl, "/srv/workspace/.git/info/exclude", "0644");
        let env_file = dir.path().join("env");
        std::fs::write(&env_file, "APP_KEY=keep-me\n").expect("env");
        push_guest(&env_file, "/srv/workspace/.env", "0640");

        // Add c2 and c3 in origin and fetch into mirror.
        std::fs::write(origin.join("app.txt"), "v2\n").expect("v2");
        run_git(&origin, &["add", "app.txt"]);
        run_git(&origin, &["commit", "--quiet", "-m", "v2"]);
        let c2 = run_git(&origin, &["rev-parse", "HEAD"]);

        std::fs::write(origin.join("app.txt"), "v3\n").expect("v3");
        run_git(&origin, &["add", "app.txt"]);
        run_git(&origin, &["commit", "--quiet", "-m", "v3"]);
        let c3 = run_git(&origin, &["rev-parse", "HEAD"]);

        run_git(
            &mirror_path,
            &[
                "fetch",
                "--quiet",
                origin.to_str().expect("utf-8"),
                "+refs/heads/main:refs/heads/main",
            ],
        );

        let checkout_lock_file = dir
            .path()
            .join("instance-99.checkout.lock")
            .display()
            .to_string();

        let container_deploy = |commit: &str| -> Result<Value, ActionError> {
            let _outer = crate::executor::instance_lock::hold(901_099);
            assert!(mirror_has_first_parent(&mirror_str, "main", commit)?);
            let before = read_worktree(&system, WORKSPACE, Some(&at))?;
            if before.workspace.dirty {
                return Err("deployment.checkout_dirty: the workspace has tracked changes".into());
            }
            let head = before
                .workspace
                .head
                .ok_or("deployment.branch_diverged: the workspace has no commit")?;
            assert_eq!(
                mirror_relation(&mirror_str, &head, commit)?,
                Relation::Behind
            );
            let tag = unique_bundle_tag();
            let host_bundle = dir.path().join(format!("deploy-{tag}.bundle"));
            let guest_bundle = format!("/tmp/workspace-{tag}.bundle");
            orbit_git::bundle_ensure(
                &system,
                &orbit_git::BundleInput::new(
                    &mirror_str,
                    "refs/heads/main",
                    host_bundle.to_str().expect("UTF-8 path"),
                )
                .expect("valid Git inputs")
                .excluding(vec![head.to_string()])
                .expect("valid Git inputs"),
            )
            .map_err(git_error)?;
            push_guest(&host_bundle, &guest_bundle, "0600");
            let _ = std::fs::remove_file(&host_bundle);
            let fetched = orbit_git::fetch(
                &system,
                &orbit_git::FetchInput::bundle(
                    WORKSPACE,
                    &guest_bundle,
                    "refs/heads/main",
                    "refs/remotes/origin/main",
                    Some(at.clone()),
                )
                .expect("valid Git inputs"),
            )
            .map_err(git_error);
            delete_guest(&guest_bundle);
            fetched?;
            let target = WorktreeTarget {
                worktree: WORKSPACE,
                lock_file: &checkout_lock_file,
                lock_wait_ms: LOCK_WAIT_MS,
                at: Some(at.clone()),
            };
            let removed =
                checkout_worktree(&system, &target, "main", commit, DeployOrigin::Manual)?;
            Ok(json!({"commit": commit, "removed_count": removed}))
        };

        // 1. Dirty work tree refuses with deployment.checkout_dirty.
        let dirty_file = dir.path().join("dirty.txt");
        std::fs::write(&dirty_file, "dirty-edit\n").expect("dirty");
        push_guest(&dirty_file, "/srv/workspace/app.txt", "0644");
        let w = read_worktree(&system, WORKSPACE, Some(&at)).expect("read dirty");
        assert!(w.workspace.dirty, "worktree_read must report dirty");
        let err = container_deploy(&c2).expect_err("dirty deploy refused");
        assert!(
            err.message().starts_with("deployment.checkout_dirty:"),
            "{err}"
        );
        assert_eq!(
            read_worktree(&system, WORKSPACE, Some(&at))
                .expect("after refusal")
                .workspace
                .head
                .as_deref(),
            Some(c1.as_str())
        );

        // Restore clean tracked file and add an untracked stray file.
        let v1_file = dir.path().join("v1.txt");
        std::fs::write(&v1_file, "v1\n").expect("v1");
        push_guest(&v1_file, "/srv/workspace/app.txt", "0644");
        let stray_file = dir.path().join("stray.txt");
        std::fs::write(&stray_file, "stray\n").expect("stray");
        push_guest(&stray_file, "/srv/workspace/stray.txt", "0644");

        // 2. Deploy commit 1 (c1 -> c2).
        let out1 = container_deploy(&c2).expect("deploy c2");
        assert_eq!(out1["removed_count"], 1, "{out1}");
        let w2 = read_worktree(&system, WORKSPACE, Some(&at)).expect("w2");
        assert_eq!(w2.workspace.branch.as_deref(), Some("main"));
        assert_eq!(w2.workspace.head.as_deref(), Some(c2.as_str()));
        assert!(!w2.workspace.dirty);
        assert_eq!(w2.untracked, 0);
        assert_eq!(
            pull_guest("/srv/workspace/app.txt").as_deref(),
            Some("v2\n")
        );
        assert_eq!(
            pull_guest("/srv/workspace/.env").as_deref(),
            Some("APP_KEY=keep-me\n")
        );
        assert!(pull_guest("/srv/workspace/stray.txt").is_none());

        // 3. Deploy commit 2 (c2 -> c3) while another holder holds the checkout flock for 200ms.
        let held = orbit_host::lock_exclusive(
            &orbit_host::NodeSystem::new(),
            &checkout_lock_file,
            Duration::from_secs(1),
        )
        .expect("hold checkout lock");
        let start = std::time::Instant::now();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(held);
        });
        let out2 = container_deploy(&c3).expect("deploy c3 after wait");
        releaser.join().expect("join");
        assert!(
            start.elapsed() >= Duration::from_millis(180),
            "deploy must wait on checkout flock"
        );
        assert_eq!(out2["removed_count"], 0, "{out2}");
        let w3 = read_worktree(&system, WORKSPACE, Some(&at)).expect("w3");
        assert_eq!(w3.workspace.branch.as_deref(), Some("main"));
        assert_eq!(w3.workspace.head.as_deref(), Some(c3.as_str()));
        assert!(!w3.workspace.dirty);
        assert_eq!(w3.untracked, 0);
        assert_eq!(
            pull_guest("/srv/workspace/app.txt").as_deref(),
            Some("v3\n")
        );
        eprintln!(
            "PROOF OK container={project}/{name} c1={c1} c2={c2} c3={c3} deploy1={out1} deploy2={out2}"
        );
    }

    #[test]
    fn action_steps_normalize_directory_inputs_before_looking_up_git_objects() {
        let mut steps = serde_json::from_value::<Vec<Step>>(json!([
            {"name": "build", "command": "true", "timeout_seconds": 30, "inputs": ["apps/web/", "composer.lock"]}
        ])).unwrap();
        check_steps(&mut steps).unwrap();
        assert_eq!(steps[0].inputs, ["apps/web", "composer.lock"]);
        steps[0].inputs.push("apps/web/".into());
        assert_eq!(check_steps(&mut steps).unwrap_err().code(), "params.steps");
    }

    #[test]
    fn params_refuse_bad_shapes() {
        let ctx = crate::executor::tests::ctx();
        let base = json!({"instance_id": 1, "instance_name": "default", "repository_url": "https://x/y",
            "branch": "main", "application": "/srv/workspace"});
        let mut bad = base.clone();
        bad["commit"] = json!("abc");
        assert_eq!(
            deploy(&ctx, &bad).unwrap_err().message(),
            "params.commit is not a full commit id"
        );
        let mut bad = base.clone();
        bad["steps"] =
            json!([{"name": "a", "command": "x", "timeout_seconds": 10, "inputs": ["../x"]}]);
        assert!(deploy(&ctx, &bad).unwrap_err().message().contains("inputs"));
        let mut bad = base;
        bad["branch"] = json!(UNBORN);
        assert_eq!(
            deploy(&ctx, &bad).unwrap_err().message(),
            "params.branch is not a branch name"
        );
        let conn =
            json!({"listen": "10.44.0.10", "port": 4800, "label": "x.shop", "title": "Shop"});
        let ok = json!({"instance_id": 1, "instance_name": "x", "repository_url": "https://x/y",
            "application": "/srv/workspace", "environment": {"content": ""}, "conn": conn.clone()});
        assert_eq!(
            parse::<CreateParams>(&ok).unwrap().mail,
            mail::Mail::Mailpit
        );
        let mut own = ok;
        own["mail"] = json!("project");
        assert_eq!(
            parse::<CreateParams>(&own).unwrap().mail,
            mail::Mail::Project
        );
        let create_bad = json!({"instance_id": 1, "instance_name": "x", "repository_url": "https://x/y",
            "application": "/srv/workspace", "environment": {"content": ""}, "seed": true,
            "source": {"instance_id": 2, "snapshot": "seed-0123abc"}, "conn": conn.clone()});
        assert_eq!(
            create(&ctx, &create_bad).unwrap_err().message(),
            "params.seed: only a default takes the seed"
        );
        let archive = json!({"name": "seed-archive-0001", "sha256": "a".repeat(64), "bytes": 10});
        let copy_from_archive = json!({"instance_id": 1, "instance_name": "x", "repository_url": "https://x/y",
            "application": "/srv/workspace", "environment": {"content": ""}, "seed_archive": archive,
            "conn": conn.clone()});
        assert_eq!(
            create(&ctx, &copy_from_archive).unwrap_err().message(),
            "params.seed_archive: only a default comes from a seed archive"
        );
        let mut bad_archive = copy_from_archive;
        bad_archive["seed"] = json!(true);
        bad_archive["seed_archive"]["sha256"] = json!("nope");
        assert!(
            create(&ctx, &bad_archive)
                .unwrap_err()
                .message()
                .starts_with("params.seed_archive.sha256")
        );
        // Every development Instance runs a Conn Server: a create without one, or with a label the CLI could misread, is
        // refused before anything runs.
        let mut no_conn = create_bad.clone();
        no_conn["seed"] = json!(false);
        no_conn.as_object_mut().unwrap().remove("conn");
        assert!(
            create(&ctx, &no_conn)
                .unwrap_err()
                .message()
                .contains("missing field `conn`")
        );
        let mut bad_label = create_bad;
        bad_label["seed"] = json!(false);
        bad_label["conn"]["label"] = json!("--help");
        assert_eq!(
            create(&ctx, &bad_label).unwrap_err().message(),
            "params.conn.label is not <instance>.<project>"
        );
    }

    #[test]
    fn a_create_takes_an_optional_base_branch_and_refuses_one_that_is_no_branch_name() {
        let ctx = crate::executor::tests::ctx();
        let conn =
            json!({"listen": "10.44.0.10", "port": 4800, "label": "x.shop", "title": "Shop"});
        let order = json!({"instance_id": 1, "instance_name": "x", "repository_url": "https://x/y",
            "branch": "task-7", "application": "/srv/workspace", "environment": {"content": ""},
            "conn": conn});
        // An older Hub sends none; the copy then starts a branch the origin lacks at its seed's commit.
        assert_eq!(parse::<CreateParams>(&order).unwrap().base_branch, None);
        let mut based = order.clone();
        based["base_branch"] = json!("main");
        assert_eq!(
            parse::<CreateParams>(&based)
                .unwrap()
                .base_branch
                .as_deref(),
            Some("main")
        );
        for bad in [
            "",
            "-main",
            "a..b",
            "main~1",
            "refs/heads/x:y",
            "x@{1}",
            "HEAD",
        ] {
            let mut order = order.clone();
            order["base_branch"] = json!(bad);
            assert_eq!(
                create(&ctx, &order).unwrap_err().message(),
                "params.base_branch is not a branch name",
                "{bad:?}"
            );
        }
    }
}
