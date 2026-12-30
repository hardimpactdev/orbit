//! The phases of the whole `instance.create` and `instance.deploy` actions, over a [`Machine`]: the Instance's container
//! as the real node holds it ([`super::Container`]), or a fake in the tests.
//!
//! Every phase is safe to run again. A phase whose result is already there is skipped: the container that exists, the
//! checkout marked for this Instance, a setup step whose record matches, the seed of the commit. So an order that comes
//! back after the agent or the Hub restarted continues from the last finished phase instead of failing. Phases that
//! converge (the `.env`, the Process units, the started units) run each time and change only what differs.
//!
//! The deploy action skips steps whose inputs match the record in `.git/orbit-deploy-steps/done`.

use orbit_proto::{
    ActionError,
    phases::{self as timings, State},
};

use std::{fmt, time::Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::phpactor::{Pending as PendingIndex, Policy as IndexPolicy};
use crate::executor::{cancellation, progress};

/// One of the Project's setup steps (`instance.create`) or dev deploy steps (`instance.deploy`), as the Hub sends
/// it. Its command may hold secrets: it never reaches a log, a progress report or an error.
#[derive(Debug, Clone, Deserialize)]
pub struct Step {
    pub name: String,
    pub command: String,
    pub timeout_seconds: u64,
    /// Workspace paths whose Git object IDs decide whether a deploy runs the step again. None: the checked-out commit
    /// decides, so the step runs on every new commit.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// A step that is not required may fail: its exit code goes into the report and the run goes on (Orbit's
    /// best-effort dev deploy step).
    #[serde(default = "required")]
    pub required: bool,
}

fn required() -> bool {
    true
}

/// A step that exited unsuccessfully or could not return a command status.
#[derive(Debug)]
pub enum StepFailure {
    /// The step's exit status, and the root-only file in the container that holds its output, if it kept any.
    Exit {
        code: i64,
        log: Option<String>,
    },
    Execution(String),
}

impl StepFailure {
    /// Turns Incus's command status into the outcome of running a step whose output went to `log`.
    pub(super) fn check_status(code: i64, log: Option<&str>) -> Result<(), Self> {
        if code == 0 {
            Ok(())
        } else {
            Err(Self::Exit {
                code,
                log: log.map(str::to_owned),
            })
        }
    }

    pub(super) fn exit_code(&self) -> Option<i64> {
        match self {
            Self::Exit { code, .. } => Some(*code),
            Self::Execution(_) => None,
        }
    }
}

impl fmt::Display for StepFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exit { code, log: None } => write!(f, "command exited with status {code}"),
            Self::Exit {
                code,
                log: Some(log),
            } => write!(
                f,
                "command exited with status {code}; its output is in {log} in the container (root only)"
            ),
            Self::Execution(error) => f.write_str(error),
        }
    }
}

impl std::error::Error for StepFailure {}

/// How the workspace's `HEAD` relates to the commit to deploy, read in the node's mirror.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// `HEAD` is the commit.
    At,
    /// The commit fast-forwards `HEAD`.
    Behind,
    /// `HEAD` is already past the commit.
    Ahead,
    /// Neither holds the other, or `HEAD` has commits the mirror lacks.
    Diverged,
}

/// What the deploy's probe reads in the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    /// The branch `HEAD` names; none when detached.
    pub branch: Option<String>,
    pub head: Option<String>,
    /// Tracked files with changes.
    pub dirty: bool,
}

/// The Instance's container and the node around it. Each method is one step a phase takes; errors carry a code first
/// (`deployment.checkout_dirty: ...`) where Orbit has one.
pub trait Machine {
    fn container_exists(&mut self) -> Result<bool, ActionError>;
    /// Makes the container; answers where it came from (`image` or `seed`).
    fn make_container(&mut self) -> Result<String, ActionError>;
    /// Release only a task copy owned by this create. A resume never calls this.
    fn rollback_fresh_task(&mut self) -> Result<(), ActionError> {
        Ok(())
    }
    /// Starts the container; a repeat changes nothing.
    fn start_container(&mut self) -> Result<(), ActionError>;
    fn address(&mut self) -> Result<String, ActionError>;
    /// Reserves the container's `address` on its NIC, so every boot keeps it.
    fn pin_address(&mut self, address: &str) -> Result<(), ActionError>;
    /// The Instance's Conn Server running and published; answers `{environment_id, version}`.
    fn start_conn(&mut self) -> Result<Value, ActionError>;
    /// Converges the running container's access to a new Instance's: its own ACL allowing nothing on its NIC, no managed
    /// hosts lines. A copy brings its default's from the seed. Answers what changed.
    fn own_access(&mut self) -> Result<Value, ActionError>;

    /// The commit the workspace was checked out at for this Instance, from its checkout mark.
    fn checkout_mark(&mut self) -> Result<Option<String>, ActionError>;
    /// Fetches the branch into the node's mirror and checks it out in a new workspace, then writes the mark. Answers the
    /// branch and commit.
    fn first_checkout(&mut self) -> Result<(String, String), ActionError>;
    /// Converges the workspace origin and on-demand GitHub credential entry points.
    fn configure_github(&mut self) -> Result<(), ActionError>;
    /// Merges the Hub's `.env` into the workspace's. Answers the key names.
    fn write_env(&mut self) -> Result<Value, ActionError>;
    /// Sets up the container's mail path to the fleet's Mailpit and, by the Project's mail setting, the stock mailer
    /// line. Answers `{proxy, mailer}`.
    fn set_up_mail(&mut self) -> Result<Value, ActionError>;
    /// Gives the container its attachments: their access and their keys in `.env`, and Laravel's
    /// cached configuration back when [`Machine::detach`] took it. A repeat changes nothing. Answers what changed, by
    /// key name.
    fn attach(&mut self) -> Result<Value, ActionError>;
    /// Takes the attachments out of the container again: their keys from `.env`, Laravel's cached
    /// configuration, which holds their values, and their access. The seed is taken in between, so it holds no live
    /// credential.
    fn detach(&mut self) -> Result<(), ActionError>;

    /// Fetches the branch into the mirror; with `wanted`, checks that the commit is on its first-parent chain.
    fn fetch(&mut self, wanted: Option<&str>) -> Result<String, ActionError>;
    fn workspace(&mut self) -> Result<Workspace, ActionError>;
    fn relation(&mut self, head: &str, commit: &str) -> Result<Relation, ActionError>;
    /// Brings `commit` into the workspace, checks it out, cleans and repacks. Answers what the clean removed.
    fn deploy_checkout(&mut self, commit: &str) -> Result<Value, ActionError>;

    /// The Git object ID of each workspace path at `HEAD`; none for a path the commit lacks.
    fn input_ids(&mut self, paths: &[String]) -> Result<Vec<Option<String>>, ActionError>;
    fn step_record(&mut self, name: &str) -> Result<Option<String>, ActionError>;
    /// Sets the step's record, or removes it with `None`; records of steps not in `keep` go.
    fn set_step_record(
        &mut self,
        name: &str,
        digest: Option<&str>,
        keep: &[String],
    ) -> Result<(), ActionError>;
    fn run_step(&mut self, step: &Step) -> Result<(), StepFailure>;

    /// Installs the Instance's Process units and removes the others. Answers the installed units.
    fn install_processes(&mut self) -> Result<Value, ActionError>;
    /// Installs FrankenPHP and starts it and the Processes that should run; waits until they are active.
    fn start_units(&mut self) -> Result<Value, ActionError>;
    /// Checks the workspace is on its branch at `commit` and every running unit is active.
    fn check(&mut self, commit: &str) -> Result<(), ActionError>;

    /// Warms the Phpactor cache for the seed. Returns an index that has yet to reach the seed.
    fn php_index(&mut self, policy: IndexPolicy) -> Result<Option<PendingIndex>, ActionError>;
    fn php_index_seeded(&mut self, index: PendingIndex) -> Result<(), ActionError>;
    /// Whole pairs in creation order, oldest first.
    fn snapshots(&mut self) -> Result<Vec<String>, ActionError>;
    /// Stops the Instance's active units; answers them.
    fn stop_units(&mut self) -> Result<Vec<String>, ActionError>;
    /// Starts `units` again and waits until they are active.
    fn resume_units(&mut self, units: &[String]) -> Result<(), ActionError>;
    /// Rewrites the closed Raft segments of the stopped inner guests that hold more disk than data
    /// ([`super::fleet::compact_segments`]); only called when [`Self::nested`], between [`Self::stop_units`] and the
    /// snapshot. Answers what it rewrote.
    fn compact_segments(&mut self) -> Result<Value, ActionError>;
    /// Trims the workspace's compilation intermediates before a nested seed's snapshot ([`super::fleet::trim`]); only
    /// called when [`Self::nested`]. Answers what it did, also when a running build made it leave everything.
    fn trim_target(&mut self) -> Result<Value, ActionError>;
    /// Writes the seed manifest right before the snapshot.
    fn write_manifest(&mut self, commit: &str) -> Result<(), ActionError>;
    fn snapshot_create(&mut self, name: &str) -> Result<(), ActionError>;
    fn snapshot_rename(&mut self, from: &str, to: &str) -> Result<(), ActionError>;
    fn snapshot_delete(&mut self, name: &str) -> Result<(), ActionError>;

    /// Whether the Instance runs a nested fleet: its seed is a pair (container and inner volume) and the `fleet` check
    /// gates it.
    fn nested(&self) -> bool {
        false
    }
    /// Brings the nested fleet onto `commit`, the workspace's, and proves it ([`super::fleet`]). A new task copy's fleet
    /// is proved for its seed's commit instead, and never changed to another. Only called when [`Self::nested`].
    fn check_fleet(&mut self, _commit: &str) -> Result<Value, ActionError> {
        Ok(Value::Null)
    }
}

/// The `fleet` phase of a nested-fleet Instance; none for a plain one. It runs before any seed is taken, so a fleet that
/// does not answer never becomes a seed and the previous pair stays.
fn fleet(
    m: &mut impl Machine,
    phases: &mut Phases,
    commit: &str,
) -> Result<Option<Value>, ActionError> {
    if !m.nested() {
        return Ok(None);
    }
    phases
        .run("fleet", || m.check_fleet(commit).map(Outcome::Done))
        .map(Some)
}

/// Adds what a nested seed take reclaimed to the `fleet` answer, which the Hub carries whole into the Operation's
/// result.
fn report_reclaimed(fleet: &mut Option<Value>, seed: &Value) {
    let Some(fleet) = fleet else { return };
    for key in ["raft_compaction", "target_trim"] {
        if let Some(reclaimed) = seed.get(key) {
            fleet[key] = reclaimed.clone();
        }
    }
}

/// What each phase took and its outcome, reported as progress while the action runs and returned in its answer.
#[derive(Debug, Default)]
pub struct Phases(timings::Phases);

/// What a phase did.
pub(super) enum Outcome<T> {
    Done(T),
    Skipped(T),
    Failed(T),
}

impl Phases {
    pub(super) fn run<T>(
        &mut self,
        name: &str,
        f: impl FnOnce() -> Result<Outcome<T>, ActionError>,
    ) -> Result<T, ActionError> {
        progress::report(name, "running", None, None);
        let t = Instant::now();
        let res = f();
        let elapsed = t.elapsed();
        let (state, answer) = match res {
            Ok(Outcome::Done(v)) => (State::Done, Ok(v)),
            Ok(Outcome::Skipped(v)) => (State::Skipped, Ok(v)),
            Ok(Outcome::Failed(v)) => (State::Failed, Ok(v)),
            Err(e) => (State::Failed, Err(e)),
        };
        self.0.record(name, state, elapsed);
        let cancelled = matches!(&answer, Err(e) if e.code() == orbit_proto::rpc::CANCELLED);
        if !cancelled {
            let seconds = timings::seconds(timings::millis(elapsed));
            progress::report(name, state.as_str(), Some(seconds), None);
        }
        answer.map_err(|e| e.in_phase(name))
    }

    pub fn to_value(&self) -> Value {
        self.0.to_value()
    }
}

fn seconds(since: Instant) -> f64 {
    timings::seconds(timings::millis(since.elapsed()))
}

/// What the create phases need besides the machine.
#[derive(Debug)]
pub struct CreatePlan<'a> {
    pub instance_id: u64,
    /// The default Instance this copy's seed came from; `None` for a default.
    pub source_instance_id: Option<u64>,
    pub steps: &'a [Step],
    /// A Project's default takes its seed.
    pub seed: bool,
    pub php_index: IndexPolicy,
    /// The create attaches databases: they reach the container before the setup steps and stay out of the seed.
    pub attachments: bool,
}

/// `instance.create`: container, checkout, `.env`, the attached databases, setup steps, Processes, start and, for a
/// default, the seed, which holds none of the attachments.
pub fn create(m: &mut impl Machine, plan: &CreatePlan<'_>) -> Result<Value, ActionError> {
    let mut phases = Phases::default();
    match create_phases(m, plan, &mut phases) {
        Ok(mut out) => {
            out["phases"] = phases.to_value();
            Ok(out)
        }
        // A failed create answers no phases.
        Err(error) => {
            tracing::info!(
                instance_id = plan.instance_id,
                code = error.code(),
                phases = %phases.to_value(),
                "instance create failed"
            );
            Err(error)
        }
    }
}

fn create_phases(
    m: &mut impl Machine,
    plan: &CreatePlan<'_>,
    phases: &mut Phases,
) -> Result<Value, ActionError> {
    let from = phases.run("container", || {
        if m.container_exists()? {
            m.start_container()?;
            Ok(Outcome::Skipped(None))
        } else {
            let from = m.make_container()?;
            m.start_container()?;
            Ok(Outcome::Done(Some(from)))
        }
    })?;
    // Before anything runs in it: a copy must not reach the servers its default attached.
    let access = phases.run("access", || m.own_access().map(Outcome::Done))?;
    // The Hub records this address as the site's upstream: the container keeps it on every boot.
    let address = phases.run("address", || m.address().map(Outcome::Done))?;
    phases.run("pin", || m.pin_address(&address).map(Outcome::Done))?;
    let (branch, commit) = phases.run("checkout", || match m.checkout_mark()? {
        Some(commit) => Ok(Outcome::Skipped((None, commit))),
        None => {
            let (branch, commit) = m.first_checkout()?;
            Ok(Outcome::Done((Some(branch), commit)))
        }
    })?;
    phases.run("github", || m.configure_github().map(Outcome::Done))?;
    // A resumed create reads its branch from the workspace it checked out before.
    let branch = match branch {
        Some(b) => Some(b),
        None => m.workspace()?.branch,
    };
    let environment = phases.run("environment", || m.write_env().map(Outcome::Done))?;
    // Before the setup steps, so a step that sends mail reaches Mailpit; it converges on every run.
    let mail = phases.run("mail", || m.set_up_mail().map(Outcome::Done))?;
    // Before the setup steps, so a step such as `php artisan migrate` runs against the attached database.
    let attached = if plan.attachments {
        Some(phases.run("attach", || m.attach().map(Outcome::Done))?)
    } else {
        None
    };
    let inherit_from = (!plan.attachments)
        .then_some(plan.source_instance_id)
        .flatten();
    let steps = phases.run("steps", || {
        steps(
            m,
            plan.instance_id,
            inherit_from,
            plan.attachments,
            plan.steps,
            &[],
            &commit,
        )
    })?;
    cancellation::checkpoint()?;
    let installed = phases.run("processes", || m.install_processes().map(Outcome::Done))?;
    let started = phases.run("start", || m.start_units().map(Outcome::Done))?;
    let conn = phases.run("conn", || m.start_conn().map(Outcome::Done))?;
    // A copy boots its inner fleet as well: the create checks it, as the default's did before its seed.
    let mut fleet = fleet(m, phases, &commit).map_err(|error| {
        if from.is_some()
            && error.code() == super::fleet::UNHEALTHY
            && let Err(cleanup) = m.rollback_fresh_task()
        {
            // Incus and guest diagnostics can contain secrets. Keep the fleet error and report only a typed code.
            return error.map_message(|message| {
                format!("{message}. Task copy cleanup failed ({})", cleanup.code())
            });
        }
        error
    })?;
    let seed = if plan.seed {
        let indexed = php_index(m, phases, plan.instance_id, plan.php_index)?;
        let seed = phases.run("seed", || {
            seed(m, &commit, false, plan.attachments, indexed)
        })?;
        report_reclaimed(&mut fleet, &seed);
        Some(seed)
    } else {
        None
    };
    Ok(json!({
        "container_from": from,
        "address": address,
        "access": access,
        "branch": branch,
        "commit": commit,
        "environment": environment,
        "mail": mail,
        "attached": attached,
        "steps": steps,
        "processes": installed,
        "units": started["units"],
        "started": started["processes"],
        "conn": conn,
        "fleet": fleet,
        "seed": seed,
    }))
}

/// `instance.setup` (Orbit's `instance:setup`): every setup step in list order, from the start, whatever a step's record
/// says. It stops at the first failure and gives each step its own timeout.
pub fn setup(m: &mut impl Machine, steps: &[Step]) -> Result<Value, ActionError> {
    let started = Instant::now();
    let mut report = Vec::new();
    for step in steps {
        cancellation::checkpoint()?;
        progress::report(&format!("step:{}", step.name), "running", None, None);
        let t = Instant::now();
        if let Err(e) = m.run_step(step) {
            progress::report(
                &format!("step:{}", step.name),
                "failed",
                Some(seconds(t)),
                None,
            );
            return Err(ActionError::coded(
                "instance.setup_step_failed",
                format_args!("step {} failed: {e}", step.name),
            ));
        }
        let secs = seconds(t);
        progress::report(&format!("step:{}", step.name), "done", Some(secs), None);
        report.push(json!({"name": step.name, "state": "done", "seconds": secs}));
    }
    cancellation::checkpoint()?;
    Ok(json!({"steps": report, "seconds": seconds(started)}))
}

/// What the deploy phases need besides the machine.
#[derive(Debug)]
pub struct DeployPlan<'a> {
    pub instance_id: u64,
    pub branch: &'a str,
    /// The commit to deploy; none deploys the branch head.
    pub commit: Option<&'a str>,
    pub steps: &'a [Step],
    /// Setup step names whose records stay in `.git/orbit-deploy-steps/done` so copies from the retaken seed can
    /// inherit them when their inputs did not change.
    pub preserve_step_records: &'a [String],
    pub php_index: IndexPolicy,
    /// The Instance's database or WebSocket attachments leave for the seed retake and come back before units restart.
    pub attachments: bool,
}

/// `instance.deploy` of a Project's default: start, fetch, probe; then checkout, setup steps, Processes, start, check
/// and the seed retake. When the workspace and seed are already at the commit, the attachments and Processes still
/// converge, so a changed Project process applies without a new commit, and so does a nested fleet.
pub fn deploy(m: &mut impl Machine, plan: &DeployPlan<'_>) -> Result<Value, ActionError> {
    let mut phases = Phases::default();
    phases.run("start", || m.start_container().map(Outcome::Done))?;
    let commit = phases.run("fetch", || m.fetch(plan.commit).map(Outcome::Done))?;
    let seed_name = format!("seed-{commit}");
    let next_name = format!("next-{commit}");
    let current = phases.run("probe", || {
        let w = m.workspace()?;
        if w.dirty {
            return Err(ActionError::coded(
                "deployment.checkout_dirty",
                "the workspace has tracked changes",
            ));
        }
        if w.branch.as_deref() != Some(plan.branch) {
            return Err(ActionError::coded(
                "deployment.branch_diverged",
                format_args!("the workspace is not on {}", plan.branch),
            ));
        }
        let head = w.head.ok_or_else(|| {
            ActionError::coded("deployment.branch_diverged", "the workspace has no commit")
        })?;
        match m.relation(&head, &commit)? {
            Relation::At | Relation::Behind => {}
            Relation::Ahead => {
                return Err(ActionError::coded(
                    "deployment.commit_behind_checkout",
                    format_args!("{commit} is older than the workspace's {head}"),
                ));
            }
            Relation::Diverged => {
                return Err(ActionError::coded(
                    "deployment.branch_diverged",
                    "the workspace and the branch have diverged",
                ));
            }
        }
        let snapshots = m.snapshots()?;
        let seeded = snapshots.contains(&seed_name) && !snapshots.contains(&next_name);
        Ok(Outcome::Done((head == commit, seeded)))
    })?;
    phases.run("github", || m.configure_github().map(Outcome::Done))?;
    cancellation::checkpoint()?;
    let cleaned = if current == (true, true) {
        None
    } else {
        Some(phases.run("checkout", || {
            if current.0 {
                Ok(Outcome::Skipped(Value::Null))
            } else {
                m.deploy_checkout(&commit).map(Outcome::Done)
            }
        })?)
    };
    if plan.attachments {
        // A redelivery can find the default still detached after the previous run took its snapshot.
        phases.run("attach", || m.attach().map(Outcome::Done))?;
    }
    let Some(cleaned) = cleaned else {
        let installed = phases.run("processes", || m.install_processes().map(Outcome::Done))?;
        let started = phases.run("start_units", || m.start_units().map(Outcome::Done))?;
        // An unchanged fleet is only read, and lets go of a previous build that was still in use at the last deploy.
        let mut proved = fleet(m, &mut phases, &commit)?;
        let indexed = php_index(m, &mut phases, plan.instance_id, plan.php_index)?;
        // Copies start from the seed, so it follows a fleet that this deploy had to change.
        let changed = proved.as_ref().is_some_and(|fleet| {
            fleet["changed"]
                .as_array()
                .is_some_and(|changed| !changed.is_empty())
        });
        if changed || indexed.is_some() {
            let seed = phases.run("seed", || {
                seed(m, &commit, changed, plan.attachments, indexed)
            })?;
            report_reclaimed(&mut proved, &seed);
        }
        return Ok(json!({
            "deployed": false,
            "commit": commit,
            "seed": seed_name,
            "processes": installed,
            "units": started["units"],
            "started": started["processes"],
            "fleet": proved,
            "phases": phases.to_value(),
        }));
    };
    let steps = phases.run("steps", || {
        steps(
            m,
            plan.instance_id,
            None,
            plan.attachments,
            plan.steps,
            plan.preserve_step_records,
            &commit,
        )
    })?;
    cancellation::checkpoint()?;
    let installed = phases.run("processes", || m.install_processes().map(Outcome::Done))?;
    let started = phases.run("start_units", || m.start_units().map(Outcome::Done))?;
    // Before the seed: a deploy whose units fail never replaces the seed (Orbit's chart checks after it).
    phases.run("check", || m.check(&commit).map(Outcome::Done))?;
    let mut fleet = fleet(m, &mut phases, &commit)?;
    let indexed = php_index(m, &mut phases, plan.instance_id, plan.php_index)?;
    let seed = phases.run("seed", || seed(m, &commit, true, plan.attachments, indexed))?;
    report_reclaimed(&mut fleet, &seed);
    Ok(json!({
        "deployed": true,
        "commit": commit,
        "cleaned": cleaned,
        "steps": steps,
        "processes": installed,
        "units": started["units"],
        "started": started["processes"],
        "fleet": fleet,
        "seed": seed,
        "phases": phases.to_value(),
    }))
}

fn php_index(
    m: &mut impl Machine,
    phases: &mut Phases,
    instance_id: u64,
    policy: IndexPolicy,
) -> Result<Option<PendingIndex>, ActionError> {
    if policy == IndexPolicy::Skip {
        return Ok(None);
    }
    phases.run("php_index", || {
        Ok(match m.php_index(policy) {
            Ok(Some(indexed)) => Outcome::Done(Some(indexed)),
            Ok(None) => Outcome::Skipped(None),
            Err(error) => {
                tracing::warn!(instance_id, %error, "Phpactor indexing failed");
                Outcome::Failed(None)
            }
        })
    })
}

/// The record a setup step leaves when it passes: the SHA-256 of the Instance, whether attachments were present, the
/// command, and its inputs' object IDs at `HEAD` (or the commit when it names no inputs). None when an input is
/// missing at the commit: the step then always runs.
#[cfg(test)]
pub fn step_digest(
    instance_id: u64,
    step: &Step,
    commit: &str,
    ids: &[Option<String>],
) -> Option<String> {
    step_digest_for(instance_id, false, step, commit, ids)
}

/// [`step_digest`] parameterized by whether database/WebSocket attachments were active when the step ran.
///
/// Leaving `attached == false` preserves the exact historical digest format; setting `attached == true` separates
/// records written against an attached external database so a seed copy without attachments never falsely inherits
/// them.
pub fn step_digest_for(
    instance_id: u64,
    attached: bool,
    step: &Step,
    commit: &str,
    ids: &[Option<String>],
) -> Option<String> {
    let mut h = Sha256::new();
    h.update(format!("instance {instance_id}\n"));
    if attached {
        h.update("attachments 1\n");
    }
    h.update(format!("command {}\n", hex(&Sha256::digest(&step.command))));
    if step.inputs.is_empty() {
        h.update(format!("commit {commit}\n"));
    } else {
        for (path, id) in step.inputs.iter().zip(ids) {
            h.update(format!("input {path} {}\n", id.as_deref()?));
        }
    }
    Some(hex(&h.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Runs each step whose record does not match, in order. A step's old record goes before it runs and its new one is
/// written after it passed, so a step that failed or was cut off runs again. When `inherit_from` names the seed's
/// default Instance (a copy with no attached databases), a step with explicit `inputs` whose seed record matches is
/// skipped without writing to disk. Answers each step's outcome.
fn steps(
    m: &mut impl Machine,
    instance_id: u64,
    inherit_from: Option<u64>,
    attached: bool,
    steps: &[Step],
    preserve: &[String],
    commit: &str,
) -> Result<Outcome<Value>, ActionError> {
    let mut keep: Vec<String> = steps.iter().map(|s| s.name.clone()).collect();
    for name in preserve {
        if !keep.contains(name) {
            keep.push(name.clone());
        }
    }
    let mut unique_paths: Vec<String> = Vec::new();
    for step in steps {
        for path in &step.inputs {
            if !unique_paths.contains(path) {
                unique_paths.push(path.clone());
            }
        }
    }
    let input_map: std::collections::BTreeMap<String, Option<String>> = if unique_paths.is_empty() {
        std::collections::BTreeMap::new()
    } else {
        let resolved = m.input_ids(&unique_paths)?;
        unique_paths.into_iter().zip(resolved).collect()
    };
    let mut report = Vec::new();
    let mut ran = false;
    for step in steps {
        cancellation::checkpoint()?;
        let ids: Vec<Option<String>> = step
            .inputs
            .iter()
            .map(|path| input_map.get(path).cloned().flatten())
            .collect();
        let digest = step_digest_for(instance_id, attached, step, commit, &ids);
        let inherited = inherit_from
            .filter(|_| !step.inputs.is_empty())
            .and_then(|src| step_digest_for(src, false, step, commit, &ids));
        let held = m.step_record(&step.name)?;
        if (digest.is_some() && held == digest) || (inherited.is_some() && held == inherited) {
            progress::report(&format!("step:{}", step.name), "skipped", None, None);
            report.push(json!({"name": step.name, "state": "skipped"}));
            continue;
        }
        m.set_step_record(&step.name, None, &keep)?;
        progress::report(&format!("step:{}", step.name), "running", None, None);
        let t = Instant::now();
        let outcome = m.run_step(step);
        let secs = seconds(t);
        ran = true;
        if let Err(e) = outcome {
            progress::report(&format!("step:{}", step.name), "failed", Some(secs), None);
            if step.required {
                return Err(ActionError::coded(
                    "deployment.step_failed",
                    format_args!("step {} failed: {e}", step.name),
                ));
            }
            // A best-effort step that failed keeps no record, so the next deploy runs it again.
            report.push(json!({"name": step.name, "state": "failed", "seconds": secs, "exit_code": e.exit_code()}));
            continue;
        }
        progress::report(&format!("step:{}", step.name), "done", Some(secs), None);
        m.set_step_record(&step.name, digest.as_deref(), &keep)?;
        let mut entry = json!({"name": step.name, "state": "done", "seconds": secs});
        if !step.required {
            entry["exit_code"] = json!(0);
        }
        report.push(entry);
    }
    let report = Value::Array(report);
    Ok(if ran || steps.is_empty() {
        Outcome::Done(report)
    } else {
        Outcome::Skipped(report)
    })
}

/// Whether the seed rules own a snapshot name: `seed-`, `next-` (a take not named yet) or `prev-` (a seed of the same
/// commit moved aside while a new one takes its name).
pub(super) fn seed_like(name: &str) -> bool {
    ["seed-", "next-", "prev-"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Names the whole `next` as `seed`. When a seed of that name exists it moves aside to `prev` first and goes only once
/// the new one holds the name, so a failure leaves the current seed under `seed` or `prev`, never neither; a failed
/// rename puts it back at once, and a run cut off in between gets it back from [`seed`]'s first step.
fn promote(
    m: &mut impl Machine,
    next: &str,
    seed: &str,
    prev: &str,
    replacing: bool,
) -> Result<(), ActionError> {
    if !replacing {
        return m.snapshot_rename(next, seed);
    }
    m.snapshot_rename(seed, prev)?;
    if let Err(e) = m.snapshot_rename(next, seed) {
        return Err(match m.snapshot_rename(prev, seed) {
            Ok(()) => e,
            Err(r) => ActionError::coded(
                "instance.container_seed_failed",
                format_args!("{e}. Putting the current seed back failed too: {r}"),
            ),
        });
    }
    m.snapshot_delete(prev)
}

/// Takes `seed-<commit>` with the units stopped (Orbit's "Take the seed snapshot"): the new seed waits under
/// `next-<commit>` until it is whole, then takes the name ([`promote`]), so a failed take never leaves half a seed and
/// never loses the current one, also when it retakes the same commit. A `next-` an earlier run left whole takes the name
/// first; a `prev-` a run cut off left goes back to `seed-` or, when the new seed holds the name, goes.
/// `retake` takes a new seed although `seed-<commit>` exists (every deploy); a create keeps it. Older seeds go last.
/// `detach` takes the attachments out for the snapshot ([`Machine::detach`]) and gives them back before any
/// unit starts again.
/// A nested take first compacts the stopped inner guests' closed Raft segments ([`Machine::compact_segments`]) and trims
/// the workspace's compilation intermediates ([`Machine::trim_target`]); either one failing is a failed take.
fn seed(
    m: &mut impl Machine,
    commit: &str,
    retake: bool,
    detach: bool,
    indexed: Option<PendingIndex>,
) -> Result<Outcome<Value>, ActionError> {
    let seed = format!("seed-{commit}");
    let next = format!("next-{commit}");
    let prev = format!("prev-{commit}");
    let mut names = m.snapshots()?;
    if names.contains(&prev) {
        if names.contains(&seed) {
            m.snapshot_delete(&prev)?;
        } else {
            m.snapshot_rename(&prev, &seed)?;
            names.push(seed.clone());
        }
        names.retain(|n| n != &prev);
    }
    let mut finished_earlier = false;
    if names.contains(&next) {
        promote(m, &next, &seed, &prev, names.contains(&seed))?;
        names.retain(|n| n != &next);
        if !names.contains(&seed) {
            names.push(seed.clone());
        }
        finished_earlier = true;
    }
    for stale in names
        .iter()
        .filter(|n| n.starts_with("next-") || n.starts_with("prev-"))
    {
        m.snapshot_delete(stale)?;
    }
    let mut compacted = None;
    let mut trimmed = None;
    let take = indexed.is_some() || (!finished_earlier && (retake || !names.contains(&seed)));
    if take {
        let units = m.stop_units()?;
        let taken = (if detach { m.detach() } else { Ok(()) })
            .and_then(|()| {
                if m.nested() {
                    compacted = Some(m.compact_segments()?);
                    trimmed = Some(m.trim_target()?);
                }
                Ok(())
            })
            .and_then(|()| {
                let t = Instant::now();
                let result = m.write_manifest(commit);
                tracing::info!(manifest_ms = t.elapsed().as_millis(), "seed manifest");
                result
            })
            .and_then(|()| m.snapshot_create(&next));
        // The attachments come back whatever the take did, before any unit starts again.
        let back = if detach { m.attach().map(drop) } else { Ok(()) };
        if let Err(e) = taken {
            // Only what this take made goes; every older seed stays for the clones.
            let _ = m.snapshot_delete(&next);
            let old = if names.iter().any(|n| n.starts_with("seed-")) {
                " The old seed stays."
            } else {
                ""
            };
            if let Err(b) = back {
                return Err(ActionError::coded(
                    "instance.container_seed_failed",
                    format_args!("{e}.{old} Restoring the attachments failed too: {b}"),
                ));
            }
            return Err(match m.resume_units(&units) {
                Ok(()) => {
                    ActionError::coded("instance.container_seed_failed", format_args!("{e}.{old}"))
                }
                Err(r) => ActionError::coded(
                    "instance.container_seed_failed",
                    format_args!("{e}.{old} Starting the units again failed too: {r}"),
                ),
            });
        }
        back.map_err(|e| {
            ActionError::coded(
                "instance.container_seed_failed",
                format_args!("restoring the attachments failed: {e}"),
            )
        })?;
        let named = promote(m, &next, &seed, &prev, names.contains(&seed));
        // The units start again whatever the rename did; a `next-` that stays whole takes the name on the next run.
        let resumed = m.resume_units(&units);
        named?;
        resumed?;
    }
    // Nested replicas can skip deployments and still refresh from an older paired seed.
    for old in m
        .snapshots()?
        .into_iter()
        .rev()
        .filter(|n| n.starts_with("seed-") && *n != seed)
        .skip(if m.nested() { 4 } else { 1 })
    {
        m.snapshot_delete(&old)?;
    }
    if let Some(indexed) = indexed
        && let Err(error) = m.php_index_seeded(indexed)
    {
        tracing::warn!(%commit, %error, "could not mark the Phpactor index as seeded");
    }
    let mut out = json!({"snapshot": seed, "commit": commit});
    if let Some(compacted) = compacted {
        out["raft_compaction"] = compacted;
    }
    if let Some(trimmed) = trimmed {
        out["target_trim"] = trimmed;
    }
    Ok(if take || finished_earlier {
        Outcome::Done(out)
    } else {
        Outcome::Skipped(out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A container in memory. `fail_at` makes one call fail once, as a crash there would end the run; `calls` lists the
    /// work each run did.
    #[derive(Debug, Default)]
    struct Fake {
        exists: bool,
        running: bool,
        mark: Option<String>,
        head: Option<String>,
        branch: Option<String>,
        dirty: bool,
        origin: String,
        records: BTreeMap<String, String>,
        inputs: BTreeMap<String, String>,
        snapshots: Vec<String>,
        units_active: bool,
        /// The address the bridge gives the container; `10.0.0.2` when empty.
        lease: String,
        /// The address its NIC reserves.
        pinned: Option<String>,
        /// The attachment keys are in the container's `.env`.
        attached: bool,
        /// The attachment rules are in the container's ACL.
        attachment_access: bool,
        /// Whether the attachments were in the container when each setup step ran.
        steps_attached: Vec<bool>,
        github_configurations: usize,
        input_id_calls: usize,
        index_pending: bool,
        step_exits: BTreeMap<String, i64>,
        /// Whether the attachments were in the container when each snapshot was taken.
        snapshots_attached: Vec<bool>,
        fail_at: Option<String>,
        calls: Vec<String>,
        /// A nested-fleet Instance: the `fleet` phase gates its seed.
        nested: bool,
        /// Its inner fleet, when a test runs the real phase on it.
        fleet: Option<InnerFleet>,
        /// A new task copy: its fleet is proved for its seed's commit, not the workspace's.
        seed_fleet: bool,
        /// What a nested take's compaction answers.
        compaction: Value,
        /// What a nested take's trim answers.
        trim: Value,
        replica: Option<Box<fleet_failure::ReplicaCopy>>,
        /// Its development mail path, when a test follows it.
        mail: Option<super::super::mail_target::tests::Created>,
    }

    #[derive(Default)]
    struct InnerFleet(super::super::fleet::tests::Fleet);

    impl std::fmt::Debug for InnerFleet {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("InnerFleet")
        }
    }

    impl Fake {
        fn call(&mut self, name: &str) -> Result<(), ActionError> {
            self.calls.push(name.to_owned());
            if self.fail_at.as_deref() == Some(name) {
                self.fail_at = None;
                return Err(format!("{name} broke").into());
            }
            Ok(())
        }
    }

    impl Machine for Fake {
        fn container_exists(&mut self) -> Result<bool, ActionError> {
            if let Some(copy) = &self.replica {
                return copy.exists();
            }
            Ok(self.exists)
        }
        fn make_container(&mut self) -> Result<String, ActionError> {
            self.call("make_container")?;
            if let Some(copy) = &mut self.replica {
                copy.make()?;
                return Ok("seed".into());
            }
            self.exists = true;
            Ok("image".into())
        }
        fn rollback_fresh_task(&mut self) -> Result<(), ActionError> {
            if let Some(copy) = &mut self.replica {
                copy.rollback()?;
            }
            Ok(())
        }
        fn start_container(&mut self) -> Result<(), ActionError> {
            self.call("start_container")?;
            if let Some(copy) = &self.replica {
                copy.start()?;
            }
            if let Some(mail) = &mut self.mail {
                mail.start();
            }
            self.running = true;
            Ok(())
        }
        fn address(&mut self) -> Result<String, ActionError> {
            Ok(match (&self.pinned, self.lease.as_str()) {
                (Some(pinned), _) => pinned.clone(),
                (None, "") => "10.0.0.2".into(),
                (None, lease) => lease.into(),
            })
        }
        fn pin_address(&mut self, address: &str) -> Result<(), ActionError> {
            match &self.pinned {
                Some(pinned) if pinned != address => Err("instance.address_changed".into()),
                _ => {
                    self.pinned = Some(address.into());
                    Ok(())
                }
            }
        }
        fn start_conn(&mut self) -> Result<Value, ActionError> {
            self.call("start_conn")?;
            Ok(json!({"environment_id": "env-3", "version": "0.7.2"}))
        }
        fn own_access(&mut self) -> Result<Value, ActionError> {
            self.call("own_access")?;
            Ok(json!({"acl": false, "hosts": false}))
        }
        fn checkout_mark(&mut self) -> Result<Option<String>, ActionError> {
            Ok(self.mark.clone())
        }
        fn first_checkout(&mut self) -> Result<(String, String), ActionError> {
            self.call("first_checkout")?;
            self.head = Some(self.origin.clone());
            self.branch = Some("main".into());
            self.mark = Some(self.origin.clone());
            Ok(("main".into(), self.origin.clone()))
        }
        fn configure_github(&mut self) -> Result<(), ActionError> {
            self.github_configurations += 1;
            Ok(())
        }
        fn write_env(&mut self) -> Result<Value, ActionError> {
            self.call("write_env")?;
            Ok(json!({}))
        }
        fn set_up_mail(&mut self) -> Result<Value, ActionError> {
            self.call("set_up_mail")?;
            if let Some(mail) = &mut self.mail {
                return Ok(json!({"proxy": mail.set_up_mail()?}));
            }
            Ok(json!({"proxy": {"status": "applied"}}))
        }
        fn attach(&mut self) -> Result<Value, ActionError> {
            self.call("attach")?;
            self.attached = true;
            self.attachment_access = true;
            Ok(json!({"environment": {"added": ["DB_PASSWORD"]}}))
        }
        fn detach(&mut self) -> Result<(), ActionError> {
            self.call("detach")?;
            self.attached = false;
            self.attachment_access = false;
            Ok(())
        }
        fn fetch(&mut self, wanted: Option<&str>) -> Result<String, ActionError> {
            self.call("fetch")?;
            Ok(wanted.unwrap_or(&self.origin).to_owned())
        }
        fn workspace(&mut self) -> Result<Workspace, ActionError> {
            Ok(Workspace {
                branch: self.branch.clone(),
                head: self.head.clone(),
                dirty: self.dirty,
            })
        }
        fn relation(&mut self, head: &str, commit: &str) -> Result<Relation, ActionError> {
            Ok(match (head, commit) {
                (h, c) if h == c => Relation::At,
                // c1, c2, c3 and c4 follow each other on the branch.
                (h, c) if h.starts_with('c') && c.starts_with('c') && h < c => Relation::Behind,
                (h, c) if h.starts_with('c') && c.starts_with('c') => Relation::Ahead,
                _ => Relation::Diverged,
            })
        }
        fn deploy_checkout(&mut self, commit: &str) -> Result<Value, ActionError> {
            self.call("deploy_checkout")?;
            self.head = Some(commit.to_owned());
            if commit == "c2" {
                self.inputs.insert("package.json".into(), "pkg2".into());
            }
            Ok(json!({"removed": 0}))
        }
        fn input_ids(&mut self, paths: &[String]) -> Result<Vec<Option<String>>, ActionError> {
            self.input_id_calls += 1;
            Ok(paths.iter().map(|p| self.inputs.get(p).cloned()).collect())
        }
        fn step_record(&mut self, name: &str) -> Result<Option<String>, ActionError> {
            Ok(self.records.get(name).cloned())
        }
        fn set_step_record(
            &mut self,
            name: &str,
            digest: Option<&str>,
            keep: &[String],
        ) -> Result<(), ActionError> {
            self.records.retain(|n, _| keep.contains(n));
            match digest {
                Some(d) => self.records.insert(name.into(), d.into()),
                None => self.records.remove(name),
            };
            Ok(())
        }
        fn run_step(&mut self, step: &Step) -> Result<(), StepFailure> {
            self.call(&format!("step:{}", step.name))
                .map_err(|error| StepFailure::Execution(error.to_string()))?;
            self.steps_attached.push(self.attached);
            StepFailure::check_status(self.step_exits.remove(&step.name).unwrap_or(0), None)
        }
        fn install_processes(&mut self) -> Result<Value, ActionError> {
            self.call("install_processes")?;
            Ok(json!({"installed": []}))
        }
        fn start_units(&mut self) -> Result<Value, ActionError> {
            self.call("start_units")?;
            self.units_active = true;
            Ok(json!({"units": ["web"], "processes": []}))
        }
        fn check(&mut self, commit: &str) -> Result<(), ActionError> {
            self.call("check")?;
            if self.head.as_deref() == Some(commit) && self.units_active {
                Ok(())
            } else {
                Err("deployment.processes_inactive".into())
            }
        }
        fn php_index(&mut self, _policy: IndexPolicy) -> Result<Option<PendingIndex>, ActionError> {
            self.call("php_index")?;
            Ok(self.index_pending.then(|| PendingIndex("unused".into())))
        }
        fn php_index_seeded(&mut self, _index: PendingIndex) -> Result<(), ActionError> {
            self.call("php_index_seeded")?;
            self.index_pending = false;
            Ok(())
        }
        fn snapshots(&mut self) -> Result<Vec<String>, ActionError> {
            Ok(self.snapshots.clone())
        }
        fn stop_units(&mut self) -> Result<Vec<String>, ActionError> {
            self.call("stop_units")?;
            self.units_active = false;
            if self.nested {
                self.call("stop_guests")?;
            }
            Ok(vec!["web".into()])
        }
        fn resume_units(&mut self, _units: &[String]) -> Result<(), ActionError> {
            self.call("resume_units")?;
            self.units_active = true;
            Ok(())
        }
        fn compact_segments(&mut self) -> Result<Value, ActionError> {
            self.call("compact_segments")?;
            Ok(self.compaction.clone())
        }
        fn trim_target(&mut self) -> Result<Value, ActionError> {
            self.call("trim_target")?;
            Ok(self.trim.clone())
        }
        fn write_manifest(&mut self, _commit: &str) -> Result<(), ActionError> {
            self.call("write_manifest")
        }
        fn snapshot_create(&mut self, name: &str) -> Result<(), ActionError> {
            if self.nested {
                let machine = std::cell::RefCell::new(&mut *self);
                super::super::machine::snapshot_inner(
                    |argv| machine.borrow_mut().call(&argv.join(" ")),
                    || machine.borrow_mut().call(&format!("inner_snapshot:{name}")),
                )?;
            }
            self.call(&format!("snapshot_create:{name}"))?;
            self.snapshots.push(name.into());
            self.snapshots_attached.push(self.attached);
            Ok(())
        }
        fn snapshot_rename(&mut self, from: &str, to: &str) -> Result<(), ActionError> {
            self.call(&format!("snapshot_rename:{from}:{to}"))?;
            let at = self
                .snapshots
                .iter()
                .position(|n| n == from)
                .ok_or("no such snapshot")?;
            self.snapshots[at] = to.into();
            Ok(())
        }
        fn snapshot_delete(&mut self, name: &str) -> Result<(), ActionError> {
            self.call(&format!("snapshot_delete:{name}"))?;
            self.snapshots.retain(|n| n != name);
            Ok(())
        }
        fn nested(&self) -> bool {
            self.nested
        }
        fn check_fleet(&mut self, _commit: &str) -> Result<Value, ActionError> {
            self.call("check_fleet")
                .map_err(|e| e.with_code("instance.nested_fleet_unhealthy"))?;
            if let Some(InnerFleet(fleet)) = &mut self.fleet {
                return if self.seed_fleet {
                    super::super::fleet::tests::prove_seed_c1(fleet)
                } else {
                    super::super::fleet::tests::converge_unchanged(fleet)
                };
            }
            Ok(json!({"guests": ["hub"]}))
        }
    }

    fn steps() -> Vec<Step> {
        vec![
            Step {
                name: "composer".into(),
                command: "composer install".into(),
                timeout_seconds: 240,
                inputs: vec!["composer.lock".into()],
                required: true,
            },
            Step {
                name: "npm".into(),
                command: "npm ci".into(),
                timeout_seconds: 240,
                inputs: vec!["package.json".into()],
                required: true,
            },
            Step {
                name: "migrate".into(),
                command: "php artisan migrate --force".into(),
                timeout_seconds: 60,
                inputs: vec![],
                required: true,
            },
        ]
    }

    fn fresh() -> Fake {
        Fake {
            origin: "c1".into(),
            inputs: BTreeMap::from([
                ("composer.lock".into(), "lock1".into()),
                ("package.json".into(), "pkg1".into()),
            ]),
            ..Fake::default()
        }
    }

    fn plan(steps: &[Step]) -> CreatePlan<'_> {
        CreatePlan {
            instance_id: 3,
            source_instance_id: None,
            steps,
            seed: true,
            php_index: IndexPolicy::Skip,
            attachments: false,
        }
    }

    mod fleet_failure;

    /// The node settled on a holder that was removed since, and this create is the first to say so: its start runs before
    /// its mail phase and must not install proxies to the stale target meanwhile, also when a cut-off create resumes.
    #[test]
    fn a_create_after_the_holder_was_removed_never_installs_mail_proxies() {
        use super::super::mail_target::tests::{Created, fleet};
        for exists in [false, true] {
            let mut m = fresh();
            m.exists = exists;
            m.mail = Some(Created::after_settling(None));
            let out = create(&mut m, &plan(&[])).unwrap();
            assert_eq!(out["mail"]["proxy"]["status"], "skipped", "{out}");
            assert_eq!(out["mail"]["proxy"]["reason"], "no_fleet_mailpit");
            assert!(m.mail.unwrap().proxied().is_empty(), "exists: {exists}");
        }
        // A copy of a default that took its seed with mail on starts with none of the default's sockets either.
        let mut m = fresh();
        m.mail = Some(Created::copied(None));
        let copy = CreatePlan {
            source_instance_id: Some(1),
            seed: false,
            ..plan(&[])
        };
        let out = create(&mut m, &copy).unwrap();
        assert_eq!(out["mail"]["proxy"]["reason"], "no_fleet_mailpit", "{out}");
        let mail = m.mail.unwrap();
        assert!(mail.inherited().is_empty(), "{:?}", mail.inherited());
        assert!(mail.proxied().is_empty());
        // The holder greets the container and its new proxies do not: skipped, so setup steps find the ports closed.
        let mut m = fresh();
        m.mail = Some(Created::after_settling(Some(fleet())).silent());
        let out = create(&mut m, &plan(&[])).unwrap();
        assert_eq!(out["mail"]["proxy"]["reason"], "mail_unreachable", "{out}");
        let mail = m.mail.unwrap();
        assert_eq!(mail.proxied(), [fleet()]);
        assert!(!mail.listens());
        // With the holder still there, the mail phase installs its own.
        let mut m = fresh();
        m.mail = Some(Created::copied(Some(fleet())));
        let out = create(&mut m, &copy).unwrap();
        assert_eq!(out["mail"]["proxy"]["status"], "applied", "{out}");
        assert_eq!(m.mail.unwrap().proxied(), [fleet()]);
        // With the holder still there, the mail phase installs them.
        let mut m = fresh();
        m.mail = Some(Created::after_settling(Some(fleet())));
        let out = create(&mut m, &plan(&[])).unwrap();
        assert_eq!(out["mail"]["proxy"]["status"], "applied", "{out}");
        assert_eq!(m.mail.unwrap().proxied(), [fleet()]);
    }

    fn attaching(steps: &[Step]) -> CreatePlan<'_> {
        CreatePlan {
            attachments: true,
            ..plan(steps)
        }
    }

    #[test]
    fn github_configuration_runs_on_create_resume_and_an_unchanged_deploy() {
        let steps = steps();
        let mut m = fresh();
        create(&mut m, &plan(&steps)).unwrap();
        assert_eq!(m.github_configurations, 1);
        let resumed = create(&mut m, &plan(&steps)).unwrap();
        assert_eq!(resumed["phases"]["checkout"]["state"], "skipped");
        assert_eq!(m.github_configurations, 2);
        let output = deploy(&mut m, &deploy_plan(&steps)).unwrap();
        assert_eq!(output["deployed"], false);
        assert_eq!(m.github_configurations, 3);
    }

    /// The attached databases reach the container before the setup steps, so `php artisan migrate` runs against them;
    /// the seed is taken with them out and they come back before the units start again.
    #[test]
    fn a_create_attaches_before_the_steps_and_seeds_without_the_attachments() {
        let steps = steps();
        let mut m = fresh();
        let out = create(&mut m, &attaching(&steps)).unwrap();
        assert_eq!(m.steps_attached, [true, true, true]);
        assert_eq!(m.snapshots_attached, [false]);
        assert!(m.attached);
        assert_eq!(
            out["attached"]["environment"]["added"],
            json!(["DB_PASSWORD"])
        );
        assert_eq!(out["phases"]["attach"]["state"], "done");
        assert_eq!(
            m.calls,
            [
                "make_container",
                "start_container",
                "own_access",
                "first_checkout",
                "write_env",
                "set_up_mail",
                "attach",
                "step:composer",
                "step:npm",
                "step:migrate",
                "install_processes",
                "start_units",
                "start_conn",
                "stop_units",
                "detach",
                "write_manifest",
                "snapshot_create:next-c1",
                "attach",
                "snapshot_rename:next-c1:seed-c1",
                "resume_units",
            ]
        );
    }

    /// The order comes back after the agent died while attaching: the attach runs again and the steps still see it.
    #[test]
    fn a_redelivered_create_attaches_again_before_the_steps() {
        let steps = steps();
        let mut m = fresh();
        m.fail_at = Some("attach".into());
        let err = create(&mut m, &attaching(&steps)).unwrap_err();
        assert!(err.message().starts_with("attach: attach broke"), "{err}");
        assert!(m.steps_attached.is_empty());
        m.calls.clear();
        create(&mut m, &attaching(&steps)).unwrap();
        assert_eq!(m.steps_attached, [true, true, true]);
        assert_eq!(m.snapshots_attached, [false]);
        assert!(m.attached);
    }

    /// A take that fails gives the attachments back before the units start again; a later run takes the seed clean.
    #[test]
    fn a_failed_seed_take_attaches_again() {
        let steps = steps();
        let mut m = fresh();
        m.fail_at = Some("snapshot_create:next-c1".into());
        let err = create(&mut m, &attaching(&steps)).unwrap_err();
        assert!(
            err.message().contains("instance.container_seed_failed"),
            "{err}"
        );
        assert!(m.attached && m.units_active);
        let tail: Vec<&str> = m
            .calls
            .iter()
            .rev()
            .take(4)
            .rev()
            .map(String::as_str)
            .collect();
        assert_eq!(
            tail,
            [
                "snapshot_create:next-c1",
                "attach",
                "snapshot_delete:next-c1",
                "resume_units"
            ]
        );
        create(&mut m, &attaching(&steps)).unwrap();
        assert_eq!(m.snapshots, ["seed-c1"]);
        assert_eq!(m.snapshots_attached, [false]);
    }

    /// Without attachments the create neither attaches nor detaches.
    #[test]
    fn a_create_without_attachments_never_attaches() {
        let steps = steps();
        let mut m = fresh();
        let out = create(&mut m, &plan(&steps)).unwrap();
        assert!(out["attached"].is_null());
        assert!(!m.calls.iter().any(|c| c == "attach" || c == "detach"));
    }

    #[test]
    fn a_setup_runs_every_step_from_the_start_whatever_its_record() {
        let mut m = fresh();
        m.records.insert("composer".into(), "anything".into());
        let out = setup(&mut m, &steps()).unwrap();
        assert_eq!(m.calls, ["step:composer", "step:npm", "step:migrate"]);
        assert_eq!(out["steps"].as_array().unwrap().len(), 3);
        // The records are the deploy's: a setup leaves them as they were.
        assert_eq!(
            m.records.get("composer").map(String::as_str),
            Some("anything")
        );
    }

    #[test]
    fn a_setup_stops_at_the_first_failure() {
        let mut m = fresh();
        m.fail_at = Some("step:npm".into());
        let err = setup(&mut m, &steps()).unwrap_err();
        assert!(
            err.message()
                .starts_with("instance.setup_step_failed: step npm failed"),
            "{err}"
        );
        assert_eq!(m.calls, ["step:composer", "step:npm"]);
    }

    #[test]
    fn setup_runs_a_list_whose_timeouts_exceed_the_retired_cap() {
        let mut machine = fresh();
        let mut steps = steps();
        steps.iter_mut().for_each(|step| step.timeout_seconds = 900);
        let result = setup(&mut machine, &steps).unwrap();
        assert_eq!(result["steps"].as_array().unwrap().len(), steps.len());
        assert_eq!(machine.calls, ["step:composer", "step:npm", "step:migrate"]);
    }

    #[test]
    fn a_create_runs_every_phase_and_takes_the_seed_through_next() {
        let steps = steps();
        let mut m = fresh();
        let out = create(&mut m, &plan(&steps)).unwrap();
        assert_eq!(out["commit"], "c1");
        assert_eq!(out["seed"]["snapshot"], "seed-c1");
        assert_eq!(m.snapshots, ["seed-c1"]);
        assert_eq!(
            m.calls,
            [
                "make_container",
                "start_container",
                "own_access",
                "first_checkout",
                "write_env",
                "set_up_mail",
                "step:composer",
                "step:npm",
                "step:migrate",
                "install_processes",
                "start_units",
                "start_conn",
                "stop_units",
                "write_manifest",
                "snapshot_create:next-c1",
                "snapshot_rename:next-c1:seed-c1",
                "resume_units",
            ]
        );
        for phase in ["container", "address", "pin"] {
            let entry = &out["phases"][phase];
            assert_eq!(entry["state"], "done", "{phase}");
            assert!(entry["seconds"].is_f64() && entry["ms"].is_u64(), "{entry}");
        }
        assert_eq!(out["conn"]["environment_id"], "env-3");
        assert_eq!(out["phases"]["conn"]["state"], "done");
    }

    /// The container keeps the address the create reports, which the Hub records as its upstream: the create
    /// reserves it on the NIC before anything runs in it, and a create that runs again keeps it. A copy reserves the
    /// address the bridge gave it, never its default's.
    #[test]
    fn a_create_pins_the_address_it_reports() {
        let steps = steps();
        let mut m = fresh();
        m.lease = "10.253.0.30".into();
        let out = create(&mut m, &plan(&steps)).unwrap();
        assert_eq!(out["address"], "10.253.0.30");
        assert_eq!(m.pinned.as_deref(), Some("10.253.0.30"));
        let again = create(&mut m, &plan(&steps)).unwrap();
        assert_eq!(again["address"], "10.253.0.30");

        let mut copy = fresh();
        copy.lease = "10.253.0.31".into();
        let out = create(&mut copy, &plan(&steps)).unwrap();
        assert_eq!(out["address"], "10.253.0.31");
        assert_eq!(copy.pinned.as_deref(), Some("10.253.0.31"));
    }

    /// The order comes back after the agent died in the second step: the container, the checkout and the first step
    /// are kept; the run continues at the step that did not finish.
    #[test]
    fn a_redelivered_create_continues_from_the_last_finished_phase() {
        let steps = steps();
        let mut m = fresh();
        m.fail_at = Some("step:npm".into());
        let err = create(&mut m, &plan(&steps)).unwrap_err();
        assert!(
            err.message()
                .starts_with("steps: deployment.step_failed: step npm failed"),
            "{err}"
        );
        m.calls.clear();
        let out = create(&mut m, &plan(&steps)).unwrap();
        assert_eq!(
            m.calls,
            [
                "start_container",
                "own_access",
                "write_env",
                "set_up_mail",
                "step:npm",
                "step:migrate",
                "install_processes",
                "start_units",
                "start_conn",
                "stop_units",
                "write_manifest",
                "snapshot_create:next-c1",
                "snapshot_rename:next-c1:seed-c1",
                "resume_units",
            ]
        );
        assert_eq!(out["phases"]["container"]["state"], "skipped");
        assert_eq!(out["phases"]["checkout"]["state"], "skipped");
        assert_eq!(out["steps"][0]["state"], "skipped");
        // A third run after everything passed only converges.
        m.calls.clear();
        let out = create(&mut m, &plan(&steps)).unwrap();
        assert_eq!(out["phases"]["seed"]["state"], "skipped");
        assert_eq!(out["phases"]["steps"]["state"], "skipped");
        assert_eq!(
            m.calls,
            [
                "start_container",
                "own_access",
                "write_env",
                "set_up_mail",
                "install_processes",
                "start_units",
                "start_conn"
            ]
        );
    }

    /// A copy brings its default's access from the seed: its own is set before the checkout and any step runs, and a run
    /// that fails there checks out nothing.
    #[test]
    fn a_create_sets_its_own_access_before_anything_runs_in_it() {
        let steps = steps();
        let mut m = fresh();
        m.fail_at = Some("own_access".into());
        let err = create(&mut m, &plan(&steps)).unwrap_err();
        assert!(
            err.message().starts_with("access: own_access broke"),
            "{err}"
        );
        assert_eq!(m.calls, ["make_container", "start_container", "own_access"]);
        m.calls.clear();
        let out = create(&mut m, &plan(&steps)).unwrap();
        assert_eq!(
            &m.calls[..3],
            ["start_container", "own_access", "first_checkout"]
        );
        assert_eq!(out["phases"]["access"]["state"], "done");
    }

    /// A crash between the snapshot and its rename leaves `next-` whole: the next run gives it the seed's name and takes
    /// no second snapshot.
    #[test]
    fn a_whole_next_snapshot_takes_the_seed_name_on_the_next_run() {
        let steps = steps();
        let mut m = fresh();
        m.fail_at = Some("snapshot_rename:next-c1:seed-c1".into());
        create(&mut m, &plan(&steps)).unwrap_err();
        assert_eq!(m.snapshots, ["next-c1"]);
        assert!(m.units_active, "the units run again after a failed seed");
        m.calls.clear();
        create(&mut m, &plan(&steps)).unwrap();
        assert_eq!(m.snapshots, ["seed-c1"]);
        assert!(
            !m.calls.iter().any(|c| c.starts_with("snapshot_create")),
            "{:?}",
            m.calls
        );
    }

    #[test]
    fn a_failed_take_keeps_the_old_seed_and_leaves_no_half_seed() {
        let mut m = fresh();
        m.snapshots = vec!["seed-c0".into()];
        m.fail_at = Some("snapshot_create:next-c1".into());
        let err = match seed(&mut m, "c1", true, false, None) {
            Err(e) => e,
            Ok(_) => panic!("the take failed"),
        };
        assert!(err.message().contains("The old seed stays."), "{err}");
        assert_eq!(m.snapshots, ["seed-c0"]);
        assert!(m.units_active);
    }

    /// A nested default checks its fleet before every seed it takes; a fleet that fails keeps the previous pair, and a
    /// plain Instance never runs the phase.
    #[test]
    fn a_nested_fleet_gates_every_seed_and_a_failing_fleet_keeps_the_previous_pair() {
        let steps = steps();
        let mut m = Fake {
            nested: true,
            ..fresh()
        };
        let out = create(&mut m, &plan(&steps)).unwrap();
        let at = |m: &Fake, call: &str| m.calls.iter().position(|c| c == call).expect(call);
        assert!(at(&m, "start_units") < at(&m, "check_fleet"));
        let sync = "sync -f /srv/inner-pool";
        assert!(at(&m, "check_fleet") < at(&m, "stop_guests"));
        assert!(at(&m, "stop_guests") < at(&m, sync));
        assert!(at(&m, sync) < at(&m, "inner_snapshot:next-c1"));
        assert!(at(&m, "inner_snapshot:next-c1") < at(&m, "snapshot_create:next-c1"));
        assert_eq!(out["phases"]["fleet"]["state"], "done");
        assert_eq!(m.snapshots, ["seed-c1"]);

        m.calls.clear();
        m.origin = "c2".into();
        m.fail_at = Some("check_fleet".into());
        let err = deploy(&mut m, &deploy_plan(&steps)).unwrap_err();
        assert!(err.to_string().contains("check_fleet broke"), "{err}");
        assert_eq!(m.snapshots, ["seed-c1"], "the previous pair stays");
        assert!(
            !m.calls.iter().any(|c| c.starts_with("snapshot_")),
            "{:?}",
            m.calls
        );

        m.calls.clear();
        m.fail_at = Some(sync.into());
        let err = deploy(&mut m, &deploy_plan(&steps)).unwrap_err();
        assert_eq!(err.code(), "instance.container_seed_failed");
        assert!(
            err.message().contains("sync -f /srv/inner-pool broke"),
            "{err}"
        );
        assert!(!m.calls.iter().any(|c| c.starts_with("inner_snapshot:")));
        assert_eq!(m.snapshots, ["seed-c1"]);
        assert!(m.units_active);

        let deployed = deploy(&mut m, &deploy_plan(&steps)).unwrap();
        assert_eq!(deployed["fleet"]["guests"], json!(["hub"]));
        // A retake that only follows a pending PHP index proves the fleet too, and answers it.
        m.index_pending = true;
        let retaken = deploy(
            &mut m,
            &DeployPlan {
                php_index: IndexPolicy::Php,
                ..deploy_plan(&steps)
            },
        )
        .unwrap();
        assert_eq!(retaken["deployed"], false);
        assert_eq!(retaken["fleet"], deployed["fleet"]);
        assert_eq!(m.snapshots, ["seed-c1", "seed-c2"]);

        let mut plain = fresh();
        let out = create(&mut plain, &plan(&steps)).unwrap();
        assert!(!plain.calls.iter().any(|c| c == "check_fleet" || c == sync));
        assert!(out["phases"].get("fleet").is_none());
        assert!(out["fleet"].is_null());
        let out = deploy(&mut plain, &deploy_plan(&steps)).unwrap();
        assert!(out["fleet"].is_null());
    }

    /// Every nested take trims between the stopped units and the snapshot and answers the outcome in `fleet`; a plain
    /// Instance and a nested copy, which takes no seed, never trim.
    #[test]
    fn only_a_nested_seed_take_trims_the_target_and_reports_it() {
        let skipped = json!({"state": "skipped", "held": "release/.cargo-lock"});
        let mut m = Fake {
            nested: true,
            trim: skipped.clone(),
            ..fresh()
        };
        let at = |m: &Fake, call: &str| m.calls.iter().position(|c| c == call).expect(call);
        let out = create(&mut m, &attaching(&[])).unwrap();
        assert_eq!(out["fleet"]["target_trim"], skipped);
        assert!(at(&m, "stop_guests") < at(&m, "trim_target"));
        assert!(at(&m, "detach") < at(&m, "trim_target"));
        assert!(at(&m, "trim_target") < at(&m, "inner_snapshot:next-c1"));

        m.calls.clear();
        m.origin = "c2".into();
        m.trim = json!({"state": "trimmed", "freed_bytes": 7});
        let out = deploy(&mut m, &deploy_plan(&[])).unwrap();
        assert_eq!(out["fleet"]["target_trim"], m.trim);
        assert!(at(&m, "stop_guests") < at(&m, "trim_target"));
        assert!(at(&m, "trim_target") < at(&m, "inner_snapshot:next-c2"));

        // No seed, no trim: an unchanged deploy and a copy.
        m.calls.clear();
        let out = deploy(&mut m, &deploy_plan(&[])).unwrap();
        assert_eq!(out["deployed"], false);
        assert!(!m.calls.contains(&"trim_target".into()));
        let mut copy = Fake {
            nested: true,
            ..fresh()
        };
        let feature = CreatePlan {
            source_instance_id: Some(1),
            seed: false,
            ..plan(&[])
        };
        create(&mut copy, &feature).unwrap();
        assert!(!copy.calls.contains(&"trim_target".into()));

        let mut plain = fresh();
        let created = create(&mut plain, &plan(&[])).unwrap();
        plain.origin = "c2".into();
        let deployed = deploy(&mut plain, &deploy_plan(&[])).unwrap();
        assert_eq!(plain.snapshots, ["seed-c1", "seed-c2"]);
        assert!(!plain.calls.contains(&"trim_target".into()));
        for out in [created, deployed] {
            assert!(out["fleet"].is_null());
            assert!(out["seed"].get("target_trim").is_none());
        }
    }

    /// A nested take compacts the stopped guests' Raft segments before the inner volume is flushed and answers what it
    /// rewrote in `fleet`. Nothing else does: no plain Instance, no copy, no deploy that takes no seed.
    #[test]
    fn only_a_nested_seed_take_compacts_raft_segments_between_the_stop_and_the_sync() {
        let compacts = |m: &Fake| m.calls.iter().any(|c| c == "compact_segments");
        let mut m = Fake {
            nested: true,
            compaction: json!({"rewritten": 3, "freed_bytes": 9}),
            ..fresh()
        };
        for origin in ["c1", "c2"] {
            m.calls.clear();
            m.origin = origin.into();
            let out = if origin == "c1" {
                create(&mut m, &plan(&[]))
            } else {
                deploy(&mut m, &deploy_plan(&[]))
            }
            .unwrap();
            assert_eq!(out["fleet"]["raft_compaction"], m.compaction);
            let at = |call: &str| m.calls.iter().position(|c| c == call).expect(call);
            assert!(at("stop_guests") < at("compact_segments"));
            assert!(at("compact_segments") < at("sync -f /srv/inner-pool"));
        }
        m.calls.clear();
        deploy(&mut m, &deploy_plan(&[])).unwrap();
        assert!(!compacts(&m), "an unchanged deploy takes no seed");

        let mut copy = Fake {
            nested: true,
            ..fresh()
        };
        let feature = CreatePlan {
            source_instance_id: Some(1),
            seed: false,
            ..plan(&[])
        };
        create(&mut copy, &feature).unwrap();
        assert!(!compacts(&copy));

        let mut plain = fresh();
        let out = create(&mut plain, &plan(&[])).unwrap();
        assert_eq!(plain.snapshots, ["seed-c1"]);
        assert!(!compacts(&plain));
        assert!(out["seed"].get("raft_compaction").is_none());
    }

    #[test]
    fn a_failed_compaction_keeps_the_previous_seed_and_resumes_the_guests_and_units() {
        let mut m = Fake {
            nested: true,
            attached: true,
            snapshots: vec!["seed-c1".into()],
            fail_at: Some("compact_segments".into()),
            ..fresh()
        };
        let Err(err) = seed(&mut m, "c2", true, true, None) else {
            panic!("the compaction failed");
        };
        assert_eq!(err.code(), "instance.container_seed_failed");
        assert!(err.message().contains("compact_segments broke"), "{err}");
        assert!(err.message().contains("The old seed stays."), "{err}");
        assert_eq!(m.snapshots, ["seed-c1"]);
        assert!(m.attached && m.units_active);
        assert_eq!(
            m.calls,
            [
                "stop_units",
                "stop_guests",
                "detach",
                "compact_segments",
                "attach",
                "snapshot_delete:next-c2",
                "resume_units",
            ]
        );
        seed(&mut m, "c2", true, true, None).unwrap();
        assert!(m.snapshots.contains(&"seed-c2".into()));
    }

    #[test]
    fn a_failed_trim_keeps_the_previous_seed_and_resumes_the_attachments_and_units() {
        let mut m = Fake {
            nested: true,
            attached: true,
            snapshots: vec!["seed-c1".into()],
            fail_at: Some("trim_target".into()),
            ..fresh()
        };
        let Err(err) = seed(&mut m, "c1", true, true, None) else {
            panic!("the trim failed");
        };
        assert_eq!(err.code(), "instance.container_seed_failed");
        assert!(err.message().contains("trim_target broke"), "{err}");
        assert!(err.message().contains("The old seed stays."), "{err}");
        assert_eq!(m.snapshots, ["seed-c1"]);
        assert!(m.attached && m.units_active);
        assert_eq!(
            m.calls,
            [
                "stop_units",
                "stop_guests",
                "detach",
                "compact_segments",
                "trim_target",
                "attach",
                "snapshot_delete:next-c1",
                "resume_units",
            ]
        );
        seed(&mut m, "c1", true, true, None).unwrap();
        assert_eq!(m.snapshots, ["seed-c1"]);
    }

    #[test]
    fn seed_pruning_keeps_five_nested_pairs_and_two_plain_seeds_across_retakes() {
        let mut m = fresh();
        m.nested = true;
        let ordered = super::super::incus::ordered_snapshots(
            [
                ("seed-aaa", "2026-01-02T00:00:00Z"),
                ("seed-zzz", "2026-01-02T01:00:00+02:00"),
                ("seed-unpaired", "2026-01-03T00:00:00Z"),
            ]
            .into_iter()
            .map(|(name, time)| (name.into(), time.into())),
        )
        .unwrap();
        m.snapshots =
            super::super::nested::paired(ordered, &["seed-zzz".into(), "seed-aaa".into()]);
        let mut plain = fresh();
        plain.snapshots = m.snapshots.clone();
        for commit in ["ccc", "ddd", "eee", "bbb", "bbb"] {
            seed(&mut m, commit, true, false, None).unwrap();
            seed(&mut plain, commit, true, false, None).unwrap();
            if commit == "bbb" {
                assert_eq!(
                    m.snapshots,
                    ["seed-aaa", "seed-ccc", "seed-ddd", "seed-eee", "seed-bbb"]
                );
                assert_eq!(plain.snapshots, ["seed-eee", "seed-bbb"]);
            }
        }
        let at = |step: &str| m.calls.iter().position(|c| c == step).unwrap();
        assert!(at("snapshot_rename:next-bbb:seed-bbb") < at("snapshot_delete:seed-zzz"));
        assert!(at("snapshot_rename:seed-bbb:prev-bbb") < at("snapshot_delete:prev-bbb"));
    }

    /// Retaking the same commit never loses the current seed: it moves aside to `prev-` until the new one holds the name;
    /// a failed rename puts it back, and a run cut off in between gets it back on the next run.
    #[test]
    fn a_same_commit_retake_keeps_the_current_seed_through_every_failure() {
        let mut m = fresh();
        m.snapshots = vec!["seed-c1".into()];
        m.fail_at = Some("snapshot_rename:next-c1:seed-c1".into());
        assert!(seed(&mut m, "c1", true, false, None).is_err());
        assert!(
            m.snapshots.contains(&"seed-c1".to_owned()),
            "{:?}",
            m.snapshots
        );
        assert!(!m.snapshots.iter().any(|n| n.starts_with("prev-")));
        assert!(m.units_active);
        // The whole next- left behind takes the name on the next run; the old seed goes only after.
        m.calls.clear();
        seed(&mut m, "c1", true, false, None).unwrap();
        assert_eq!(m.snapshots, ["seed-c1"]);
        assert_eq!(
            m.calls[..3],
            [
                "snapshot_rename:seed-c1:prev-c1",
                "snapshot_rename:next-c1:seed-c1",
                "snapshot_delete:prev-c1"
            ]
        );

        // A run cut off after the old seed moved aside: the next run puts it back before anything else.
        let mut m = fresh();
        m.snapshots = vec!["prev-c1".into()];
        seed(&mut m, "c1", false, false, None).unwrap();
        assert_eq!(m.calls[0], "snapshot_rename:prev-c1:seed-c1");
        assert_eq!(m.snapshots, ["seed-c1"]);
    }

    fn deployed(m: &mut Fake, steps: &[Step]) {
        create(m, &plan(steps)).unwrap();
        m.calls.clear();
    }

    fn deploy_plan(steps: &[Step]) -> DeployPlan<'_> {
        DeployPlan {
            instance_id: 3,
            branch: "main",
            commit: None,
            steps,
            preserve_step_records: &[],
            php_index: IndexPolicy::Skip,
            attachments: false,
        }
    }

    #[test]
    fn phpactor_warms_a_default_before_each_new_seed() {
        let mut m = fresh();
        m.index_pending = true;
        let create_plan = CreatePlan {
            php_index: IndexPolicy::Php,
            ..plan(&[])
        };
        let deploy_plan = DeployPlan {
            php_index: IndexPolicy::Php,
            ..deploy_plan(&[])
        };
        let created = create(&mut m, &create_plan).unwrap();
        assert_eq!(created["phases"]["php_index"]["state"], "done");
        let at = |calls: &[String], name| calls.iter().position(|call| call == name).unwrap();
        assert!(at(&m.calls, "php_index") < at(&m.calls, "snapshot_create:next-c1"));

        m.calls.clear();
        m.origin = "c2".into();
        m.index_pending = true;
        let deployed = deploy(&mut m, &deploy_plan).unwrap();
        assert_eq!(deployed["phases"]["php_index"]["state"], "done");
        assert!(at(&m.calls, "deploy_checkout") < at(&m.calls, "php_index"));
        assert!(at(&m.calls, "php_index") < at(&m.calls, "snapshot_create:next-c2"));

        m.calls.clear();
        let unchanged = deploy(&mut m, &deploy_plan).unwrap();
        assert_eq!(unchanged["phases"]["php_index"]["state"], "skipped");
        assert!(
            !m.calls
                .iter()
                .any(|call| call.starts_with("snapshot_create:"))
        );
    }

    #[test]
    fn phpactor_failure_leaves_create_and_deploy_usable_and_retries_on_same_commit() {
        let mut m = fresh();
        m.fail_at = Some("php_index".into());
        let create_plan = CreatePlan {
            php_index: IndexPolicy::Php,
            ..plan(&[])
        };
        let deploy_plan = DeployPlan {
            php_index: IndexPolicy::Php,
            ..deploy_plan(&[])
        };
        let created = create(&mut m, &create_plan).unwrap();
        assert_eq!(created["phases"]["php_index"]["state"], "failed");
        assert_eq!(m.snapshots, ["seed-c1"]);
        assert!(m.units_active);

        m.origin = "c2".into();
        m.fail_at = Some("php_index".into());
        let deployed = deploy(&mut m, &deploy_plan).unwrap();
        assert_eq!(deployed["phases"]["php_index"]["state"], "failed");
        assert_eq!(m.snapshots, ["seed-c1", "seed-c2"]);
        assert!(m.units_active);

        m.index_pending = true;
        let retried = deploy(&mut m, &deploy_plan).unwrap();
        assert_eq!(retried["phases"]["php_index"]["state"], "done");
        assert_eq!(retried["phases"]["seed"]["state"], "done");
        assert!(m.units_active);
    }

    #[test]
    fn a_failed_same_commit_snapshot_leaves_the_warm_index_pending() {
        let mut m = fresh();
        create(&mut m, &plan(&[])).unwrap();
        m.index_pending = true;
        m.fail_at = Some("snapshot_create:next-c1".into());
        let deploy_plan = DeployPlan {
            php_index: IndexPolicy::Php,
            ..deploy_plan(&[])
        };

        assert!(deploy(&mut m, &deploy_plan).is_err());
        assert!(m.index_pending);
        assert_eq!(m.snapshots, ["seed-c1"]);
        assert!(m.units_active);

        let retried = deploy(&mut m, &deploy_plan).unwrap();
        assert_eq!(retried["phases"]["seed"]["state"], "done");
        assert!(!m.index_pending);
        assert_eq!(m.snapshots, ["seed-c1"]);
    }

    #[test]
    fn feature_create_never_indexes_even_with_a_php_policy() {
        let mut m = fresh();
        m.index_pending = true;
        let create_plan = CreatePlan {
            seed: false,
            php_index: IndexPolicy::Php,
            ..plan(&[])
        };
        let created = create(&mut m, &create_plan).unwrap();
        assert!(created["phases"].get("php_index").is_none());
        assert!(!m.calls.contains(&"php_index".into()));
    }

    #[test]
    fn a_deploy_of_an_unchanged_default_only_converges_its_processes() {
        let steps = steps();
        let mut m = fresh();
        deployed(&mut m, &steps);
        let out = deploy(&mut m, &deploy_plan(&steps)).unwrap();
        assert_eq!(out["deployed"], false);
        assert_eq!(out["seed"], "seed-c1");
        // No checkout, step, check or seed: the Process units converge to the order's list and start.
        assert_eq!(
            m.calls,
            [
                "start_container",
                "fetch",
                "install_processes",
                "start_units"
            ]
        );
        assert_eq!(out["started"], json!([]));
        assert_eq!(out["phases"]["processes"]["state"], "done");
    }

    /// A retry of the same commit reaches the fleet: it collects a build that a proxy still drained at the last deploy,
    /// and converts nodes an earlier orbit-agent seeded with folders of their own, whose seed it retakes. A deploy that
    /// then finds nothing to do restarts and seeds nothing.
    #[test]
    fn an_unchanged_nested_deploy_collects_converts_and_then_leaves_the_fleet_alone() {
        use super::super::fleet::tests::unchanged;
        let mut m = Fake {
            nested: true,
            ..fresh()
        };
        deployed(&mut m, &[]);
        let mut fleet = unchanged();
        fleet.collects = Some(Ok("deferred /srv/orbit-agent/0123456789ab\n".into()));
        m.fleet = Some(InnerFleet(fleet));
        let seeds = |m: &Fake| {
            m.calls
                .iter()
                .filter(|c| c.starts_with("snapshot_create:"))
                .count()
        };
        let out = deploy(&mut m, &deploy_plan(&[])).unwrap();
        assert_eq!(out["deployed"], false);
        assert_eq!(out["fleet"]["collected"], false);

        m.fleet.as_mut().unwrap().0.collects = None;
        let out = deploy(&mut m, &deploy_plan(&[])).unwrap();
        assert_eq!(out["fleet"]["collected"], true);
        assert_eq!(seeds(&m), 0, "the proved fleet did not change");

        m.fleet.as_mut().unwrap().0.converting = vec!["app-dev".into(), "app-prod".into()];
        let out = deploy(&mut m, &deploy_plan(&[])).unwrap();
        assert_eq!(out["deployed"], false);
        assert_eq!(out["fleet"]["changed"], json!(["agents"]));
        assert_eq!(out["fleet"]["converged"], true);
        assert_eq!(seeds(&m), 1, "copies start from the converted fleet");
        assert_eq!(m.snapshots, ["seed-c1"]);

        m.calls.clear();
        m.fleet.as_mut().unwrap().0.ran.clear();
        let out = deploy(&mut m, &deploy_plan(&[])).unwrap();
        assert_eq!(out["fleet"]["changed"], json!([]));
        assert_eq!(out["fleet"]["converged"], false);
        assert!(
            !m.calls
                .iter()
                .any(|c| c == "stop_units" || c == "stop_guests")
        );
        assert_eq!(seeds(&m), 0);

        // A fleet that fails keeps the seed and fails the deploy.
        m.fail_at = Some("check_fleet".into());
        let err = deploy(&mut m, &deploy_plan(&[])).unwrap_err();
        assert_eq!(err.code(), "instance.nested_fleet_unhealthy");
        assert_eq!(m.snapshots, ["seed-c1"]);
    }

    /// A new commit that changes only `package.json`: composer is skipped, npm and the step without inputs run, and the
    /// seed is retaken for the new commit and the previous seed stays available for refresh.
    #[test]
    fn a_deploy_runs_only_the_steps_whose_inputs_changed_and_retakes_the_seed() {
        let steps = steps();
        let mut m = fresh();
        deployed(&mut m, &steps);
        m.origin = "c2".into();
        let out = deploy(&mut m, &deploy_plan(&steps)).unwrap();
        assert_eq!(out["deployed"], true);
        assert_eq!(out["seed"]["snapshot"], "seed-c2");
        let states: Vec<_> = out["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["name"].as_str().unwrap(), s["state"].as_str().unwrap()))
            .collect();
        assert_eq!(
            states,
            [
                ("composer", "skipped"),
                ("npm", "done"),
                ("migrate", "done")
            ]
        );
        assert_eq!(m.snapshots, ["seed-c1", "seed-c2"]);
        let at = |c: &str| m.calls.iter().position(|x| x == c).unwrap();
        assert!(at("check") < at("snapshot_create:next-c2"));
    }

    /// A database attached after the create (`instance:database:add`) is in the container when a deploy retakes the
    /// seed: it leaves for the snapshot and comes back before the units start again.
    #[test]
    fn a_deploy_retakes_the_seed_without_the_attached_databases() {
        let steps = steps();
        let mut m = fresh();
        deployed(&mut m, &steps);
        m.attached = true;
        m.snapshots_attached.clear();
        m.origin = "c2".into();
        let plan = DeployPlan {
            attachments: true,
            ..deploy_plan(&steps)
        };
        deploy(&mut m, &plan).unwrap();
        assert_eq!(m.snapshots, ["seed-c1", "seed-c2"]);
        assert_eq!(m.snapshots_attached, [false]);
        assert!(m.attached && m.units_active);
        let at = |c: &str| m.calls.iter().position(|x| x == c).unwrap();
        assert!(at("stop_units") < at("detach"));
        assert!(at("detach") < at("snapshot_create:next-c2"));
        let restored = m.calls.iter().rposition(|c| c == "attach").unwrap();
        assert!(at("snapshot_create:next-c2") < restored);
        assert!(restored < at("resume_units"));
    }

    #[test]
    fn a_redelivered_deploy_restores_attachments_before_steps_and_units() {
        let steps = steps();
        let mut m = fresh();
        deployed(&mut m, &steps);
        // The agent stopped after taking next-c2, with no attachment keys or ACL rules in the default.
        m.head = Some("c2".into());
        m.origin = "c2".into();
        m.snapshots.push("next-c2".into());
        m.units_active = false;
        m.attached = false;
        m.calls.clear();
        m.steps_attached.clear();
        let plan = DeployPlan {
            attachments: true,
            ..deploy_plan(&steps)
        };
        let out = deploy(&mut m, &plan).unwrap();
        assert_eq!(out["seed"]["snapshot"], "seed-c2");
        assert_eq!(m.snapshots, ["seed-c1", "seed-c2"]);
        assert!(m.attached, "the running default needs its credentials");
        assert!(
            m.attachment_access,
            "the running default needs its ACL rules"
        );
        assert!(!m.steps_attached.is_empty());
        assert!(m.steps_attached.iter().all(|&attached| attached));
        let at = |c: &str| m.calls.iter().position(|x| x == c).unwrap();
        assert!(at("attach") < at("start_units"));
    }

    #[test]
    fn a_redelivered_deploy_continues_from_the_last_finished_phase() {
        let steps = steps();
        let mut m = fresh();
        deployed(&mut m, &steps);
        m.origin = "c2".into();
        m.fail_at = Some("step:migrate".into());
        deploy(&mut m, &deploy_plan(&steps)).unwrap_err();
        assert_eq!(
            m.snapshots,
            ["seed-c1"],
            "a failed deploy keeps the old seed"
        );
        m.calls.clear();
        let out = deploy(&mut m, &deploy_plan(&steps)).unwrap();
        assert_eq!(out["phases"]["checkout"]["state"], "skipped");
        assert!(!m.calls.contains(&"deploy_checkout".to_owned()));
        assert!(!m.calls.contains(&"step:npm".to_owned()));
        assert!(m.calls.contains(&"step:migrate".to_owned()));
        assert_eq!(m.snapshots, ["seed-c1", "seed-c2"]);
    }

    #[test]
    fn a_deploy_refuses_a_dirty_or_diverged_workspace() {
        let steps = steps();
        let mut m = fresh();
        deployed(&mut m, &steps);
        m.origin = "c2".into();
        m.dirty = true;
        let err = deploy(&mut m, &deploy_plan(&steps)).unwrap_err();
        assert!(
            err.message()
                .starts_with("probe: deployment.checkout_dirty"),
            "{err}"
        );
        m.dirty = false;
        m.head = Some("local".into());
        let err = deploy(&mut m, &deploy_plan(&steps)).unwrap_err();
        assert!(
            err.message()
                .starts_with("probe: deployment.branch_diverged"),
            "{err}"
        );
        m.head = Some("c2".into());
        m.origin = "c1".into();
        let err = deploy(&mut m, &deploy_plan(&steps)).unwrap_err();
        assert!(
            err.message()
                .starts_with("probe: deployment.commit_behind_checkout"),
            "{err}"
        );
        assert!(!m.calls.contains(&"deploy_checkout".to_owned()));
    }

    #[test]
    fn a_step_digest_follows_its_inputs_or_the_commit() {
        let s = &steps();
        let a = step_digest(3, &s[0], "c1", &[Some("lock1".into())]);
        assert_eq!(a, step_digest(3, &s[0], "c2", &[Some("lock1".into())]));
        assert_ne!(a, step_digest(3, &s[0], "c1", &[Some("lock2".into())]));
        assert_ne!(a, step_digest(4, &s[0], "c1", &[Some("lock1".into())]));
        assert_ne!(
            a,
            step_digest_for(3, true, &s[0], "c1", &[Some("lock1".into())])
        );
        assert_eq!(step_digest(3, &s[0], "c1", &[None]), None);
        assert_ne!(
            step_digest(3, &s[2], "c1", &[]),
            step_digest(3, &s[2], "c2", &[])
        );
    }

    #[test]
    fn a_seed_copy_inherits_matching_input_gated_step_records_and_runs_unscoped_steps() {
        let steps = steps();
        let mut default = fresh();
        create(&mut default, &plan(&steps)).unwrap();

        // Simulate cloning the seed snapshot into copy instance 9: inherits files and step records.
        let mut copy = fresh();
        copy.records = default.records.clone();
        let copy_plan = CreatePlan {
            instance_id: 9,
            source_instance_id: Some(3),
            steps: &steps,
            seed: false,
            php_index: IndexPolicy::Skip,
            attachments: false,
        };
        let out = create(&mut copy, &copy_plan).unwrap();
        let states: Vec<_> = out["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["name"].as_str().unwrap(), s["state"].as_str().unwrap()))
            .collect();
        assert_eq!(
            states,
            [
                ("composer", "skipped"),
                ("npm", "skipped"),
                ("migrate", "done"),
            ]
        );
        // Batched input resolution: one `input_ids` call across both composer and npm.
        assert_eq!(copy.input_id_calls, 1);
        assert!(!copy.calls.contains(&"step:composer".to_owned()));
        assert!(!copy.calls.contains(&"step:npm".to_owned()));
        assert!(copy.calls.contains(&"step:migrate".to_owned()));

        // If an input changed on the copy's branch, that step runs while unchanged ones still skip.
        let mut branch_copy = fresh();
        branch_copy.records = default.records.clone();
        branch_copy
            .inputs
            .insert("package.json".into(), "pkg2".into());
        let out = create(&mut branch_copy, &copy_plan).unwrap();
        let states: Vec<_> = out["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["name"].as_str().unwrap(), s["state"].as_str().unwrap()))
            .collect();
        assert_eq!(
            states,
            [
                ("composer", "skipped"),
                ("npm", "done"),
                ("migrate", "done"),
            ]
        );
    }

    #[test]
    fn a_seed_copy_with_attachments_or_from_attached_seed_does_not_inherit_step_records() {
        let steps = steps();
        let mut unattached_default = fresh();
        create(&mut unattached_default, &plan(&steps)).unwrap();

        // Copy attaches its own DB: never skips inherited records.
        let mut attached_copy = fresh();
        attached_copy.records = unattached_default.records.clone();
        let out = create(
            &mut attached_copy,
            &CreatePlan {
                instance_id: 9,
                source_instance_id: Some(3),
                steps: &steps,
                seed: false,
                php_index: IndexPolicy::Skip,
                attachments: true,
            },
        )
        .unwrap();
        assert!(
            out["steps"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["state"] == "done")
        );

        // Default ran steps while attached to an external DB: unattached copy must not inherit them.
        let mut attached_default = fresh();
        create(&mut attached_default, &attaching(&steps)).unwrap();
        let mut unattached_copy = fresh();
        unattached_copy.records = attached_default.records.clone();
        let out = create(
            &mut unattached_copy,
            &CreatePlan {
                instance_id: 10,
                source_instance_id: Some(3),
                steps: &steps,
                seed: false,
                php_index: IndexPolicy::Skip,
                attachments: false,
            },
        )
        .unwrap();
        assert!(
            out["steps"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["state"] == "done")
        );
    }

    #[test]
    fn a_deploy_preserves_setup_step_records_not_in_dev_deploy_steps() {
        let setup_steps = steps();
        let mut m = fresh();
        create(&mut m, &plan(&setup_steps)).unwrap();
        assert!(m.records.contains_key("npm"));

        // Dev deploy only runs composer + migrate, but preserves setup step `npm`.
        let dev_steps = vec![setup_steps[0].clone(), setup_steps[2].clone()];
        let preserve = vec!["composer".into(), "npm".into(), "migrate".into()];
        m.origin = "c2".into();
        let deploy_plan = DeployPlan {
            instance_id: 3,
            branch: "main",
            commit: None,
            steps: &dev_steps,
            preserve_step_records: &preserve,
            php_index: IndexPolicy::Skip,
            attachments: false,
        };
        deploy(&mut m, &deploy_plan).unwrap();
        assert!(
            m.records.contains_key("npm"),
            "dev deploy must not prune active setup-step records"
        );
    }

    /// A dev deploy step that is not required may fail: the deploy goes on, reports its exit code and keeps no record,
    /// so the next deploy runs it again. A required step that fails stops the deploy.
    #[test]
    fn a_best_effort_step_reports_its_exit_code_and_the_deploy_goes_on() {
        let mut steps = steps();
        steps[2].required = false;
        let mut m = fresh();
        deployed(&mut m, &steps);
        m.origin = "c2".into();
        m.step_exits.insert("migrate".into(), 3);
        let out = deploy(&mut m, &deploy_plan(&steps)).unwrap();
        assert_eq!(out["deployed"], true);
        let migrate = &out["steps"].as_array().unwrap()[2];
        assert_eq!(migrate["state"], "failed");
        assert_eq!(migrate["exit_code"], 3);
        assert!(!m.records.contains_key("migrate"));
        m.origin = "c3".into();
        let out = deploy(&mut m, &deploy_plan(&steps)).unwrap();
        assert_eq!(out["steps"].as_array().unwrap()[2]["exit_code"], 0);
        m.origin = "c4".into();
        m.fail_at = Some("step:migrate".into());
        let out = deploy(&mut m, &deploy_plan(&steps)).unwrap();
        assert_eq!(
            out["steps"].as_array().unwrap()[2]["exit_code"],
            Value::Null
        );
        steps[2].required = true;
        m.origin = "c5".into();
        m.step_exits.insert("migrate".into(), 3);
        let err = deploy(&mut m, &deploy_plan(&steps)).unwrap_err();
        assert_eq!(err.code(), "deployment.step_failed");
        assert_eq!(err.phase(), Some("steps"));
        assert_eq!(
            err.message(),
            "steps: deployment.step_failed: step migrate failed: command exited with status 3"
        );
    }

    /// A required setup step that fails reports `failed` before the action ends, so its phase never stays `running`.
    #[test]
    fn a_failed_required_step_reports_failed() {
        use std::sync::{Arc, Mutex};
        let steps = steps();
        let mut m = fresh();
        m.fail_at = Some("step:migrate".into());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let err = {
            let seen = Arc::clone(&seen);
            let _scope = progress::scope(
                "op.0",
                Box::new(move |p| {
                    seen.lock().expect("seen").push((p.phase, p.state));
                }),
            );
            create(&mut m, &plan(&steps)).unwrap_err()
        };
        assert!(
            err.message()
                .starts_with("steps: deployment.step_failed: step migrate failed"),
            "{err}"
        );
        let seen = seen.lock().expect("seen");
        let last = |phase: &str| {
            seen.iter()
                .rev()
                .find(|(p, _)| p == phase)
                .map(|(_, s)| s.as_str())
        };
        assert_eq!(last("step:migrate"), Some("failed"));
        assert_eq!(last("steps"), Some("failed"));
        assert_eq!(last("step:npm"), Some("done"));
    }
}
