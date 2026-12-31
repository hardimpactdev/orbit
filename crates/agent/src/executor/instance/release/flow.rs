//! The phases of a production release, `instance.deploy` and `instance.rollback`, over [`Releases`]: the node's release
//! containers and files ([`super::node`]), or a fake in the tests.
//!
//! Ported from Orbit's `instance-release-phase.py` (phases `build`, `clone`, `park-preparation`, `ready`, `switch`,
//! `public-ready`, `switch-back`, `retire`, `release-unused`, `readback`, `recover`). Orbit's Swamp workflow called the
//! script once per phase; here one whole action runs them in order and the same journal makes each phase resumable:
//!
//! - `operation.json` records what this Operation did (`built`, `cloned`, `switch_started`, `verified`, ...). A phase that
//!   finished is skipped when the order comes again, after an agent or Hub restart, and a phase that was cut off runs
//!   again from its last saved step.
//! - A failure runs `release_unused` in the same action, as Orbit's workflow always does: before the public check passed,
//!   the previous live serves again and the candidate and its seal go; after it, the new live keeps serving.
//! - A later Operation that finds an earlier one's journal unfinished (its agent died and the Hub gave up) finishes
//!   that one's cleanup first, as Orbit's `recover` does, then starts its own.

use orbit_proto::ActionError;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::super::phases::{Outcome, Phases, Step};

/// How long a former live may keep queued response bytes before it stops anyway (Orbit's `RESPONSE_WAIT_SECONDS`).

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Deploy,
    Rollback,
}

/// What the Hub admitted for this Operation.
#[derive(Debug, Clone)]
pub struct Plan {
    pub operation: String,
    pub action: Action,
    /// The commit to serve: a new build, or the retained `old` for a rollback.
    pub sha: String,
    /// The commit the Hub saw live at admission.
    pub expected_live: Option<String>,
    /// Deploy steps that build the release in preparation (Orbit's `before_activation`).
    pub steps: Vec<Step>,
    /// Deploy steps that run in the new live once the public check passed (Orbit's `after_activation`). A rollback runs
    /// none.
    pub after_steps: Vec<Step>,
    /// SHA-256 of the admitted params: a retry with other input is refused.
    pub digest: String,
}

/// A unit the release runs and the state the Instance wants it in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unit {
    pub name: String,
    pub running: bool,
}

/// A unit of the previous live as the switch found it, so a switch back restores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitState {
    pub name: String,
    pub active: bool,
    pub enabled: bool,
}

/// The node's `inventory.json`: the serving and the retained commit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub live: Option<String>,
    pub old: Option<String>,
}

/// What the node keeps of a release that served (`<container>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub artifact: String,
    pub units: Vec<Unit>,
    pub build_bytes: u64,
    /// Internal LAN services (SSR / Nightwatch) exposed by a split worker release.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposed_services: Vec<orbit_proto::production::ExposedService>,
}

/// One Operation's `operation.json`. Every flag is set once its phase step finished.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Journal {
    pub operation: String,
    pub action: Option<Action>,
    pub sha: String,
    pub plan_digest: String,
    pub previous: Option<String>,
    pub previous_old: Option<String>,
    pub units: Vec<Unit>,
    pub completed_steps: Vec<String>,
    /// Steps that are not required and failed.
    pub failed_steps: Vec<String>,
    /// After-activation steps that started in live; one started and not completed was cut off and never runs again.
    pub started_steps: Vec<String>,
    pub preparer_awake: bool,
    pub checkout_ready: bool,
    pub built: bool,
    pub artifact: Option<String>,
    pub build_bytes: u64,
    pub candidate_attempted: bool,
    pub cloned: bool,
    pub parked: bool,
    pub rollback_awake: bool,
    pub ready: bool,
    pub address: Option<String>,
    pub switch_started: bool,
    pub initial_statuses: Vec<u16>,
    pub saved_upstream: Option<String>,
    pub previous_work: Vec<UnitState>,
    pub switched: bool,
    pub reversing: bool,
    pub reversed: bool,
    pub verified: bool,
    pub quiesced: bool,
    pub parked_previous: bool,
    pub retired: bool,
    pub cleaned: bool,
}

impl Journal {
    fn action(&self) -> Action {
        self.action.unwrap_or(Action::Deploy)
    }
}

/// The node's release containers and files. Each method is one step a phase takes and is safe to repeat; errors carry
/// Orbit's code first where it has one.
pub trait Releases {
    fn journal(&mut self) -> Result<Option<Journal>, ActionError>;
    fn save_journal(&mut self, j: &Journal) -> Result<(), ActionError>;
    fn inventory(&mut self) -> Result<Inventory, ActionError>;
    fn save_inventory(&mut self, inventory: &Inventory) -> Result<(), ActionError>;
    /// The short commit ([`short`]) of the release the `live` link selects.
    fn live_link(&mut self) -> Result<Option<String>, ActionError>;
    /// Where the node's Caddy sends the Instance's sites (`host:port`); `None` while they answer 503.
    fn upstream(&mut self) -> Result<Option<String>, ActionError>;
    /// The upstream of a release at `address`.
    fn dial_to(&self, address: &str) -> String;
    fn record(&mut self, sha: &str) -> Result<Option<Record>, ActionError>;
    fn save_record(&mut self, sha: &str, record: &Record) -> Result<(), ActionError>;

    /// Makes or starts the preparation container for this Operation.
    fn wake_preparation(&mut self) -> Result<(), ActionError>;
    /// Checks the commit out in preparation with its `.env`, shared links, web server and units, all disabled.
    fn prepare_checkout(&mut self) -> Result<Vec<Unit>, ActionError>;
    /// The Git object ID of each workspace path at `HEAD` in preparation; none for a path the commit lacks.
    fn input_ids(&mut self, paths: &[String]) -> Result<Vec<Option<String>>, ActionError>;
    /// The recorded digest of a `before_activation` step in preparation, if any.
    fn step_record(&mut self, name: &str) -> Result<Option<String>, ActionError>;
    /// Sets a `before_activation` step's record in preparation, or removes it with `None`; records of steps not in `keep` go.
    fn set_step_record(
        &mut self,
        name: &str,
        digest: Option<&str>,
        keep: &[String],
    ) -> Result<(), ActionError>;
    /// Runs a deploy step in preparation (`None`) or in the release `sha`.
    fn run_step(&mut self, release: Option<&str>, step: &Step) -> Result<(), ActionError>;
    /// The content digest of preparation's build. The candidate is a copy-on-write clone of preparation's sealed
    /// snapshot, so it holds the same files by construction and is never digested again.
    fn digest(&mut self) -> Result<String, ActionError>;
    fn build_bytes(&mut self) -> Result<u64, ActionError>;
    /// Seals preparation as `built-<operation>`, clones the candidate from it and starts it.
    fn clone_candidate(&mut self, artifact: &str) -> Result<(), ActionError>;
    /// Gives the candidate the attachments' access again. It keeps preparation's NIC and ACL, but
    /// its image's hosts template writes `/etc/hosts` anew on copy, which drops the attachments' hosts lines.
    fn candidate_access(&mut self, sha: &str) -> Result<(), ActionError>;
    fn park_preparation(&mut self) -> Result<(), ActionError>;
    /// Starts the retained release again with the current `.env` and units (rollback). Answers the units.
    fn reawaken(&mut self, sha: &str) -> Result<Vec<Unit>, ActionError>;
    /// Starts a stopped release; a running one stays.
    fn resume(&mut self, sha: &str) -> Result<(), ActionError>;
    /// The candidate's private checks: commit, links, web server, PHP extensions, three exact 200s. Answers its address.
    fn ready(&mut self, sha: &str, check_links: bool) -> Result<String, ActionError>;
    fn capture_work(&mut self, sha: &str) -> Result<Vec<UnitState>, ActionError>;
    fn public_statuses(&mut self) -> Result<Vec<u16>, ActionError>;
    /// Switches the Instance's sites to `upstream` through Caddy's admin socket (`None`: they answer 503), then points
    /// the `live` link; puts both back on any failure.
    fn route_switch(
        &mut self,
        upstream: Option<&str>,
        live: Option<&str>,
    ) -> Result<(), ActionError>;
    fn set_autostart(&mut self, sha: &str, on: bool) -> Result<(), ActionError>;
    /// Stops timers first and waits for their runs, then the Processes.
    fn stop_work(&mut self, sha: &str, units: &[String]) -> Result<(), ActionError>;
    fn restore_work(&mut self, sha: &str, units: &[UnitState]) -> Result<(), ActionError>;
    /// Enables and starts the running units and the web server, then sets autostart.
    fn enable(&mut self, sha: &str, units: &[Unit]) -> Result<(), ActionError>;
    /// Disables the web server without stopping it, so the candidate keeps serving until Caddy switches away.
    fn disable_web(&mut self, sha: &str) -> Result<(), ActionError>;
    /// Stops and disables the web server. The stop returns once FrankenPHP has finished its in-flight requests and
    /// exited, so the release is drained when it returns.
    fn stop_web(&mut self, sha: &str) -> Result<(), ActionError>;
    fn public_probe(&mut self) -> Result<(), ActionError>;
    fn units_active(&mut self, sha: &str, units: &[Unit]) -> Result<(), ActionError>;
    /// Proves that `sha`'s web unit and running service `units` stay active with unchanged `NRestarts` across the
    /// stability window (`gw:families/instance/stability.rs`).
    fn units_stable(&mut self, sha: &str, units: &[Unit]) -> Result<(), ActionError>;
    /// Stopped with autostart off.
    fn parked(&mut self, sha: &str) -> Result<bool, ActionError>;
    fn running(&mut self, sha: &str) -> Result<bool, ActionError>;
    /// Stops the release and keeps it for rollback.
    fn retire(&mut self, sha: &str) -> Result<(), ActionError>;
    /// Deletes a release that does not autostart, and its record.
    fn discard(&mut self, sha: &str) -> Result<(), ActionError>;
    /// Deletes the `built-<operation>` snapshot that `operation` left in preparation.
    fn discard_seal(&mut self, operation: &str) -> Result<(), ActionError>;
    fn address(&mut self, sha: &str) -> Result<String, ActionError>;
    fn artifact(&mut self, sha: &str) -> Result<String, ActionError>;
}

fn invalid(what: &str) -> ActionError {
    ActionError::coded("deployment.selection_invalid", what)
}

fn save(m: &mut impl Releases, j: &Journal) -> Result<(), ActionError> {
    m.save_journal(j)
}

/// The first 12 hex digits of a commit (all of it when shorter), which name its release and its `live` link.
pub fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

fn check_selection(m: &mut impl Releases, expected: Option<&str>) -> Result<(), ActionError> {
    if m.live_link()?.as_deref() != expected.map(short) {
        return Err(invalid("the node's live link changed"));
    }
    Ok(())
}

/// `instance.deploy` or `instance.rollback` of a production Instance. Answers the phases' seconds and what serves.
pub fn run(m: &mut impl Releases, plan: &Plan) -> Result<Value, ActionError> {
    let mut phases = Phases::default();
    let mut inventory = m.inventory()?;
    let mut fresh = false;
    let mut j = match m.journal()? {
        Some(j) if j.operation == plan.operation => {
            if j.sha != plan.sha || j.plan_digest != plan.digest {
                return Err(invalid("admitted release input changed on retry"));
            }
            j
        }
        Some(mut earlier) if !(earlier.retired || earlier.cleaned) => {
            phases.run("recover", || {
                release_unused(m, &mut earlier, &inventory).map(Outcome::Done)
            })?;
            inventory = m.inventory()?;
            fresh = true;
            Journal::default()
        }
        _ => {
            fresh = true;
            Journal::default()
        }
    };
    if fresh {
        check_selection(m, plan.expected_live.as_deref())?;
        if inventory.live != plan.expected_live {
            return Err(invalid("admitted live differs from the release inventory"));
        }
        match plan.action {
            Action::Deploy
                if [&inventory.live, &inventory.old].contains(&&Some(plan.sha.clone())) =>
            {
                return Err(invalid(
                    "the commit is already retained as live or old: deploy another commit, or roll back to old",
                ));
            }
            Action::Rollback if inventory.old.as_deref() != Some(plan.sha.as_str()) => {
                return Err(ActionError::coded(
                    "rollback.release_not_retained",
                    "the selected release is not old",
                ));
            }
            _ => {}
        }
        j = Journal {
            operation: plan.operation.clone(),
            action: Some(plan.action),
            sha: plan.sha.clone(),
            plan_digest: plan.digest.clone(),
            previous: inventory.live.clone(),
            previous_old: inventory.old.clone(),
            ..Journal::default()
        };
        save(m, &j)?;
    }
    let forward = forward(m, plan, &mut j, &mut phases);
    let cleanup = phases.run(
        if forward.is_ok() {
            "retire"
        } else {
            "release_unused"
        },
        || release_unused(m, &mut j, &inventory).map(Outcome::Done),
    );
    match (forward, cleanup) {
        (Ok(()), Ok(())) => {}
        (Err(e), Ok(())) => return Err(e),
        (Err(e), Err(c)) => {
            let code = if e.code() == orbit_proto::rpc::CANCELLED {
                c.code()
            } else {
                e.code()
            }
            .to_owned();
            return Err(e
                .map_message(|text| format!("{text}; the cleanup failed too: {c}"))
                .with_code(code));
        }
        (Ok(()), Err(c)) => {
            return Err(c.map_message(|text| format!("{text}; the new release serves")));
        }
    }
    Ok(json!({
        "action": j.action(),
        "commit": j.sha,
        "artifact": j.artifact,
        "address": j.address,
        "previous": j.previous,
        "best_effort_failed": j.failed_steps,
        "phases": phases.to_value(),
    }))
}

/// Build (or wake the retained release), check, switch and verify.
fn forward(
    m: &mut impl Releases,
    plan: &Plan,
    j: &mut Journal,
    phases: &mut Phases,
) -> Result<(), ActionError> {
    if !j.switch_started {
        crate::executor::cancellation::checkpoint()?;
    }
    match j.action() {
        Action::Deploy => {
            phases.run("build", || build(m, plan, j))?;
            phases.run("clone", || {
                if j.cloned {
                    return Ok(Outcome::Skipped(()));
                }
                j.candidate_attempted = true;
                save(m, j)?;
                let artifact = j
                    .artifact
                    .clone()
                    .ok_or_else(|| invalid("no sealed build"))?;
                m.clone_candidate(&artifact)?;
                m.candidate_access(&j.sha)?;
                j.cloned = true;
                save(m, j).map(Outcome::Done)
            })?;
        }
        Action::Rollback => phases.run("wake", || {
            if j.built {
                return Ok(Outcome::Skipped(()));
            }
            let record = m
                .record(&j.sha)?
                .ok_or_else(|| invalid("the retained release has no record"))?;
            if m.artifact(&j.sha)? != record.artifact {
                return Err(invalid("the retained release differs from its record"));
            }
            j.rollback_awake = true;
            save(m, j)?;
            j.units = m.reawaken(&j.sha)?;
            j.artifact = Some(record.artifact);
            j.build_bytes = record.build_bytes;
            j.built = true;
            save(m, j).map(Outcome::Done)
        })?,
    }
    phases.run("ready", || {
        if j.ready {
            return Ok(Outcome::Skipped(()));
        }
        // A retained release already served with its own public/storage link.
        let address = m.ready(&j.sha, j.action() == Action::Deploy)?;
        j.address = Some(address);
        j.ready = true;
        save(m, j).map(Outcome::Done)
    })?;
    if !j.switch_started {
        crate::executor::cancellation::checkpoint()?;
    }
    phases.run("switch", || switch(m, j))?;
    phases.run("public", || public_ready(m, j))?;
    if j.action() == Action::Deploy && !plan.after_steps.is_empty() {
        phases.run("after", || after(m, plan, j))?;
    }
    // Park preparation only after the candidate is serving, verified, and after-activation steps have finished.
    // Parking is a resource optimization and never fails an already-verified release.
    if j.action() == Action::Deploy {
        let _ = phases.run("park", || Ok(park_best_effort(m, j)));
    }
    Ok(())
}

/// Orbit's `after`: each `after_activation` step in the new live, which already serves. A failed required step fails the
/// Operation and the new live keeps serving. Unlike a build step, a step a crash cut off never runs again: it ran on
/// traffic, so it fails as interrupted.
fn after(m: &mut impl Releases, plan: &Plan, j: &mut Journal) -> Result<Outcome<()>, ActionError> {
    let mut ran = false;
    for (index, step) in plan.after_steps.iter().enumerate() {
        let key = format!("after-{index}");
        if j.completed_steps.contains(&key) {
            continue;
        }
        let failed = |e: &str| {
            ActionError::coded(
                "deployment.step_failed",
                format_args!(
                    "after-activation step {} ({}) {e}; the new release serves",
                    index + 1,
                    step.name
                ),
            )
        };
        if j.started_steps.contains(&key) {
            return Err(failed("was interrupted"));
        }
        j.started_steps.push(key.clone());
        save(m, j)?;
        ran = true;
        if let Err(e) = m.run_step(Some(&j.sha.clone()), step) {
            if step.required {
                return Err(failed(&format!("failed: {e}")));
            }
            j.failed_steps.push(step.name.clone());
        }
        j.completed_steps.push(key);
        save(m, j)?;
    }
    Ok(if ran {
        Outcome::Done(())
    } else {
        Outcome::Skipped(())
    })
}

/// Digest of a `before_activation` step's command and declared input object IDs at `HEAD`.
/// Returns `None` when the step declares no inputs or any declared input is absent at `HEAD` (so the step always runs).
pub fn production_step_digest(step: &Step, ids: &[Option<String>]) -> Option<String> {
    if step.inputs.is_empty() || ids.len() != step.inputs.len() {
        return None;
    }
    let mut h = Sha256::new();
    h.update("production\n");
    h.update(format!("command {:x}\n", Sha256::digest(&step.command)));
    for (path, id) in step.inputs.iter().zip(ids) {
        h.update(format!("input {path} {}\n", id.as_deref()?));
    }
    Some(format!("{:x}", h.finalize()))
}

/// Orbit's `build`: wake preparation, check out and install, run the build steps, measure and seal.
fn build(m: &mut impl Releases, plan: &Plan, j: &mut Journal) -> Result<Outcome<()>, ActionError> {
    if j.built {
        return Ok(Outcome::Skipped(()));
    }
    j.preparer_awake = true;
    save(m, j)?;
    m.wake_preparation()?;
    if !j.checkout_ready {
        j.units = m.prepare_checkout()?;
        j.checkout_ready = true;
        save(m, j)?;
    }
    let step_names: Vec<String> = plan.steps.iter().map(|s| s.name.clone()).collect();
    // Batch all distinct declared input paths into one guest git lookup across all before_activation steps.
    let mut all_inputs: Vec<String> = Vec::new();
    for (index, step) in plan.steps.iter().enumerate() {
        let key = format!("before-{index}");
        if j.completed_steps.contains(&key) {
            continue;
        }
        for path in &step.inputs {
            if !all_inputs.contains(path) {
                all_inputs.push(path.clone());
            }
        }
    }
    let input_map: std::collections::HashMap<String, Option<String>> = if all_inputs.is_empty() {
        std::collections::HashMap::new()
    } else {
        let ids = m.input_ids(&all_inputs)?;
        all_inputs.into_iter().zip(ids).collect()
    };
    for (index, step) in plan.steps.iter().enumerate() {
        crate::executor::cancellation::checkpoint()?;
        let key = format!("before-{index}");
        if j.completed_steps.contains(&key) {
            continue;
        }
        let digest = if step.inputs.is_empty() {
            None
        } else {
            let ids: Vec<Option<String>> = step
                .inputs
                .iter()
                .map(|path| input_map.get(path).cloned().flatten())
                .collect();
            production_step_digest(step, &ids)
        };
        if digest.is_some() && m.step_record(&step.name)? == digest {
            crate::executor::progress::report(
                &format!("step:{}", step.name),
                "skipped",
                None,
                None,
            );
            j.completed_steps.push(key);
            save(m, j)?;
            continue;
        }
        if !step.inputs.is_empty() {
            m.set_step_record(&step.name, None, &step_names)?;
        }
        // Off traffic, so a step a crash cut off runs again, as the development deploy runs it again. A step that is not
        // required may fail: the build goes on (Orbit's best-effort step).
        if let Err(e) = m.run_step(None, step) {
            if step.required {
                return Err(ActionError::coded(
                    "deployment.step_failed",
                    format_args!("build step {} ({}) failed: {e}", index + 1, step.name),
                ));
            }
            j.failed_steps.push(step.name.clone());
        } else if let Some(d) = digest.as_deref() {
            m.set_step_record(&step.name, Some(d), &step_names)?;
        }
        j.completed_steps.push(key);
        save(m, j)?;
    }
    let artifact = m.digest()?;
    if !artifact
        .strip_prefix("sha256:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(ActionError::coded(
            "deployment.step_failed",
            "invalid build digest",
        ));
    }
    j.build_bytes = m.build_bytes()?;
    j.artifact = Some(artifact);
    j.built = true;
    save(m, j).map(Outcome::Done)
}

fn park_best_effort(m: &mut impl Releases, j: &mut Journal) -> Outcome<()> {
    if j.parked || !j.preparer_awake {
        return Outcome::Skipped(());
    }
    match m.park_preparation() {
        Ok(()) => {
            j.parked = true;
            if let Err(error) = save(m, j) {
                tracing::warn!(%error, "saving parked preparation journal state failed");
            }
            Outcome::Done(())
        }
        Err(error) => {
            tracing::warn!(%error, "parking preparation container failed; continuing after verified release");
            Outcome::Skipped(())
        }
    }
}

fn switch(m: &mut impl Releases, j: &mut Journal) -> Result<Outcome<()>, ActionError> {
    if j.switched {
        check_selection(m, Some(&j.sha))?;
        return Ok(Outcome::Skipped(()));
    }
    if !j.ready {
        return Err(ActionError::coded(
            "deployment.not_ready",
            "the candidate has not passed readiness",
        ));
    }
    if !j.switch_started {
        check_selection(m, j.previous.as_deref())?;
        if let Some(previous) = j.previous.clone() {
            m.resume(&previous)?;
            j.previous_work = m.capture_work(&previous)?;
        } else {
            // A new Instance has no former release: a switch back is checked against the site's answer now.
            j.initial_statuses = m.public_statuses()?;
        }
        j.saved_upstream = m.upstream()?;
        j.switch_started = true;
        save(m, j)?;
    }
    if j.reversed || j.reversing {
        reverse(m, j)?;
        return Err(ActionError::coded(
            "deployment.switch_failed",
            "this Operation is restoring its predecessor",
        ));
    }
    match switch_over(m, j) {
        Ok(()) => {
            j.switched = true;
            save(m, j).map(Outcome::Done)
        }
        Err(e) => match reverse(m, j) {
            Ok(()) => Err(ActionError::coded(
                "deployment.switch_failed",
                format_args!("restored the previous selection: {e}"),
            )),
            Err(r) => Err(ActionError::coded(
                "deployment.switch_failed",
                format_args!("{e}; restoring the previous selection failed too: {r}"),
            )),
        },
    }
}

fn switch_over(m: &mut impl Releases, j: &Journal) -> Result<(), ActionError> {
    let address = j.address.as_deref().ok_or("the candidate has no address")?;
    let upstream = m.dial_to(address);
    m.route_switch(Some(&upstream), Some(&j.sha))?;
    // Only one release may run the Processes, even if the node reboots mid-switch.
    if let Some(previous) = &j.previous {
        m.set_autostart(previous, false)?;
        let names: Vec<String> = j.previous_work.iter().map(|u| u.name.clone()).collect();
        m.stop_work(previous, &names)?;
    }
    m.enable(&j.sha, &j.units)
}

/// Orbit's `switch-back`: the candidate stops serving and working, the previous live serves and works as before.
fn reverse(m: &mut impl Releases, j: &mut Journal) -> Result<(), ActionError> {
    if !j.switch_started || j.reversed || j.verified {
        return Ok(());
    }
    j.reversing = true;
    save(m, j)?;
    let names: Vec<String> = j.units.iter().map(|u| u.name.clone()).collect();
    m.stop_work(&j.sha, &names)?;
    // Disable boot autostart without stopping FrankenPHP yet: Caddy still sends live traffic to the candidate until
    // `route_switch` moves it back; `release_unused` stops and drains it afterwards (Orbit's `instance-release-phase.py`).
    m.disable_web(&j.sha)?;
    m.set_autostart(&j.sha, false)?;
    if let Some(previous) = j.previous.clone() {
        m.resume(&previous)?;
        m.enable(&previous, &[])?;
        m.restore_work(&previous, &j.previous_work)?;
    }
    m.route_switch(j.saved_upstream.as_deref(), j.previous.as_deref())?;
    if let Err(e) = verify_restored(m, j) {
        // The retained guest stops either way, so a later rollback can select it again (`gw:families/instance/rollback.rs`).
        if j.action() == Action::Rollback && j.rollback_awake && !m.parked(&j.sha)? {
            let _ = m.retire(&j.sha);
        }
        return Err(e);
    }
    j.switched = false;
    j.reversed = true;
    save(m, j)
}

fn verify_restored(m: &mut impl Releases, j: &Journal) -> Result<(), ActionError> {
    let restored = Inventory {
        live: j.previous.clone(),
        old: j.previous_old.clone(),
    };
    if m.inventory()? != restored {
        return Err(invalid("different inventory after switch-back"));
    }
    check_selection(m, j.previous.as_deref())?;
    if m.upstream()? != j.saved_upstream {
        return Err(invalid("different upstream after switch-back"));
    }
    if let Some(previous) = &j.previous {
        m.public_probe()?;
        let restored: Vec<Unit> = j
            .previous_work
            .iter()
            .filter(|u| u.active && u.name.ends_with(".service"))
            .map(|u| Unit {
                name: u.name.clone(),
                running: true,
            })
            .collect();
        m.units_stable(previous, &restored)
            .map_err(|e| ActionError::coded("deployment.restore_unstable", format_args!("{e}")))
    } else if m.public_statuses()? != j.initial_statuses {
        Err(ActionError::coded(
            "deployment.switch_failed",
            "the site's earlier answer was not restored",
        ))
    } else {
        Ok(())
    }
}

fn public_ready(m: &mut impl Releases, j: &mut Journal) -> Result<Outcome<()>, ActionError> {
    if j.verified {
        return Ok(Outcome::Skipped(()));
    }
    if !j.switched {
        return Err(ActionError::coded(
            "deployment.switch_failed",
            "the candidate has not switched",
        ));
    }
    check_selection(m, Some(&j.sha))?;
    m.public_probe()?;
    m.units_active(&j.sha, &j.units)?;
    m.units_stable(&j.sha, &j.units)
        .map_err(|e| ActionError::coded("deployment.not_ready", format_args!("{e}")))?;
    let record = Record {
        artifact: j.artifact.clone().ok_or("no artifact")?,
        units: j.units.clone(),
        build_bytes: j.build_bytes,
        exposed_services: Vec::new(),
    };
    m.save_record(&j.sha, &record)?;
    // The journal records `verified` before `inventory.json` names the new live: a crash between the two then retires
    // (which writes the inventory again) instead of switching back to a predecessor the inventory no longer names.
    j.verified = true;
    save(m, j)?;
    save_verified_inventory(m, j)?;
    Ok(Outcome::Done(()))
}

/// Makes `inventory.json` name this Operation's release as live and its predecessor as old; writes only on a change.
fn save_verified_inventory(m: &mut impl Releases, j: &Journal) -> Result<(), ActionError> {
    let verified = Inventory {
        live: Some(j.sha.clone()),
        old: j.previous.clone(),
    };
    if m.inventory()? != verified {
        m.save_inventory(&verified)?;
    }
    Ok(())
}

/// Stops `sha`'s web server once ([`Releases::stop_web`]), which finishes its in-flight requests.
fn drain(m: &mut impl Releases, j: &mut Journal, sha: &str) -> Result<(), ActionError> {
    if j.quiesced {
        return Ok(());
    }
    m.stop_web(sha)?;
    j.quiesced = true;
    save(m, j)
}

/// Orbit's `retire`: the former live drains and stops, kept for rollback; the release before it goes.
fn retire(m: &mut impl Releases, j: &mut Journal) -> Result<(), ActionError> {
    check_selection(m, Some(&j.sha))?;
    save_verified_inventory(m, j)?;
    if let Some(previous) = j.previous.clone()
        && !j.parked_previous
    {
        if !m.parked(&previous)? {
            drain(m, j, &previous)?;
            m.retire(&previous)?;
        }
        j.parked_previous = true;
        save(m, j)?;
    }
    if let Some(old) = j.previous_old.clone()
        && old != j.sha
        && Some(&old) != j.previous.as_ref()
    {
        m.discard(&old)?;
    }
    let _ = park_best_effort(m, j);
    j.retired = true;
    save(m, j)
}

/// Orbit's `release-unused`, run after every Operation: retire after a verified release, else put the previous selection
/// back and remove what this Operation made.
fn release_unused(
    m: &mut impl Releases,
    j: &mut Journal,
    inventory: &Inventory,
) -> Result<(), ActionError> {
    if j.retired || j.cleaned {
        return Ok(());
    }
    // An agent that died after `inventory.json` named this release live (journals written before `verified` was saved
    // first) passed the public check: the release serves and is retired, never switched back.
    if !j.verified && j.switch_started && m.inventory()?.live.as_deref() == Some(j.sha.as_str()) {
        j.verified = true;
        save(m, j)?;
    }
    if j.verified {
        return retire(m, j);
    }
    reverse(m, j)?;
    check_selection(m, j.previous.as_deref())?;
    let sha = j.sha.clone();
    match j.action() {
        Action::Rollback => {
            // The target may have served before the reversal: it drains before it stops again.
            if j.rollback_awake && inventory.old.as_deref() == Some(&sha) && !m.parked(&sha)? {
                drain(m, j, &sha)?;
                m.retire(&sha)?;
            }
        }
        Action::Deploy => {
            if j.candidate_attempted
                && inventory.live.as_deref() != Some(&sha)
                && inventory.old.as_deref() != Some(&sha)
            {
                if j.switch_started && m.running(&sha)? {
                    drain(m, j, &sha)?;
                }
                m.discard(&sha)?;
                // Recovery cleans up an earlier Operation: its seal carries that Operation's id.
                m.discard_seal(&j.operation)?;
            }
        }
    }
    let _ = park_best_effort(m, j);
    j.cleaned = true;
    save(m, j)
}

/// The worker side of `instance.release_read`: `{live, old, artifact, exposed_services, old_exposed_services}` from the inventory, the live
/// link and the releases' records, without checking Caddy upstreams.
pub fn worker_readback<R: Releases>(r: &mut R) -> Result<Value, ActionError> {
    let inventory = r.inventory()?;
    if r.live_link()?.as_deref() != inventory.live.as_deref().map(short) {
        return Err(ActionError::coded(
            "deployment.selection_invalid",
            "the node's live link changed",
        ));
    }
    let mut recorded = |sha: &Option<String>| -> Result<_, ActionError> {
        let record = sha.as_deref().map(|sha| r.record(sha)).transpose()?;
        Ok(record.flatten())
    };
    let live = recorded(&inventory.live)?;
    // What a rollback has the web node reach.
    let old = recorded(&inventory.old)?;
    let artifact = match (&live, &inventory.live) {
        (Some(record), _) => Some(record.artifact.clone()),
        (None, Some(live)) => Some(r.artifact(live)?),
        (None, None) => None,
    };
    let services = |record: Option<Record>| record.map(|r| r.exposed_services).unwrap_or_default();
    Ok(json!({
        "live": inventory.live,
        "old": inventory.old,
        "artifact": artifact,
        "exposed_services": services(live),
        "old_exposed_services": services(old),
    }))
}

/// Reports the live release after checking its link and the upstream read through Caddy's admin socket.
pub fn readback(m: &mut impl Releases) -> Result<Value, ActionError> {
    let inventory = m.inventory()?;
    check_selection(m, inventory.live.as_deref())?;
    let (address, artifact) = match &inventory.live {
        Some(live) => {
            let address = m.address(live)?;
            if m.upstream()? != Some(m.dial_to(&address)) {
                return Err(invalid("the upstream differs from the selected container"));
            }
            (Some(address), Some(m.artifact(live)?))
        }
        None if m.upstream()?.is_some() => {
            return Err(invalid(
                "the upstream differs from an empty release inventory",
            ));
        }
        None => (None, None),
    };
    Ok(
        json!({"live": inventory.live, "old": inventory.old, "address": address, "artifact": artifact}),
    )
}

#[cfg(test)]
mod tests;
