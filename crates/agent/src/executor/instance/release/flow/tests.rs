use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};

use super::*;

/// One release container in memory: its units and whether each is active.
#[derive(Debug, Clone, Default)]
struct Box_ {
    running: bool,
    autostart: bool,
    web: bool,
    web_enabled: bool,
    units: BTreeMap<String, bool>,
    unstable: bool,
    artifact: String,
}

impl Box_ {
    /// Whether any Process or timer runs here.
    fn work(&self) -> bool {
        self.units.values().any(|a| *a)
    }

    fn active(&self, unit: &str) -> bool {
        self.units.get(unit).copied().unwrap_or(false)
    }
}

const QUEUE: &str = "orbit-process-1-queue.service";
const TIMER: &str = "orbit-schedule-1.timer";
const IDLE_TIMER: &str = "orbit-schedule-2.timer";

/// The units each release installs: a running queue, an enabled Schedule and a disabled one.
fn installed() -> Vec<Unit> {
    [(QUEUE, true), (TIMER, true), (IDLE_TIMER, false)]
        .map(|(name, running)| Unit {
            name: name.into(),
            running,
        })
        .to_vec()
}

/// The node in memory. Its journal goes through JSON as the file does. `crash_at` panics at a call, as an agent that
/// dies there; `fail_at` makes it fail once. `calls` lists the work each run did.
#[derive(Debug, Default)]
struct Fake {
    journal: Option<String>,
    inventory: Inventory,
    link: Option<String>,
    upstream: Option<String>,
    records: BTreeMap<String, Record>,
    releases: BTreeMap<String, Box_>,
    prep: Option<bool>,
    prep_tree: String,
    step_inputs: BTreeMap<String, String>,
    step_records: BTreeMap<String, String>,
    /// The `built-<operation>` snapshots preparation holds.
    seals: BTreeSet<String>,
    operation: String,
    sha: String,
    public_down: bool,
    crash_at: Option<String>,
    fail_at: Option<String>,
    calls: Vec<String>,
    digests: u32,
}

impl Fake {
    fn call(&mut self, name: &str) -> Result<(), ActionError> {
        self.calls.push(name.to_owned());
        if self.crash_at.as_deref() == Some(name) {
            self.crash_at = None;
            panic!("the agent died at {name}");
        }
        if self.fail_at.as_deref() == Some(name) {
            self.fail_at = None;
            return Err(format!("{name} broke").into());
        }
        Ok(())
    }

    fn release(&mut self, sha: &str) -> &mut Box_ {
        self.releases.get_mut(sha).expect("release exists")
    }

    fn did(&self, name: &str) -> bool {
        self.calls.iter().any(|c| c == name)
    }
}

impl Releases for Fake {
    fn journal(&mut self) -> Result<Option<Journal>, ActionError> {
        Ok(self
            .journal
            .as_deref()
            .map(|t| serde_json::from_str(t).expect("journal")))
    }
    fn save_journal(&mut self, j: &Journal) -> Result<(), ActionError> {
        self.journal = Some(serde_json::to_string(j).expect("journal"));
        Ok(())
    }
    fn inventory(&mut self) -> Result<Inventory, ActionError> {
        Ok(self.inventory.clone())
    }
    fn save_inventory(&mut self, inventory: &Inventory) -> Result<(), ActionError> {
        self.call("save_inventory")?;
        self.inventory = inventory.clone();
        Ok(())
    }
    fn live_link(&mut self) -> Result<Option<String>, ActionError> {
        Ok(self.link.clone())
    }
    fn upstream(&mut self) -> Result<Option<String>, ActionError> {
        Ok(self.upstream.clone())
    }
    fn dial_to(&self, address: &str) -> String {
        format!("{address}:8080")
    }
    fn record(&mut self, sha: &str) -> Result<Option<Record>, ActionError> {
        Ok(self.records.get(sha).cloned())
    }
    fn save_record(&mut self, sha: &str, record: &Record) -> Result<(), ActionError> {
        self.records.insert(sha.into(), record.clone());
        Ok(())
    }
    fn wake_preparation(&mut self) -> Result<(), ActionError> {
        self.call("wake_preparation")?;
        self.prep = Some(true);
        Ok(())
    }
    fn prepare_checkout(&mut self) -> Result<Vec<Unit>, ActionError> {
        self.call("prepare_checkout")?;
        self.prep_tree = self.sha.clone();
        Ok(installed())
    }
    fn input_ids(&mut self, paths: &[String]) -> Result<Vec<Option<String>>, ActionError> {
        Ok(paths
            .iter()
            .map(|p| self.step_inputs.get(p).cloned())
            .collect())
    }
    fn step_record(&mut self, name: &str) -> Result<Option<String>, ActionError> {
        Ok(self.step_records.get(name).cloned())
    }
    fn set_step_record(
        &mut self,
        name: &str,
        digest: Option<&str>,
        keep: &[String],
    ) -> Result<(), ActionError> {
        self.step_records
            .retain(|k, _| keep.iter().any(|allowed| allowed == k));
        match digest {
            Some(d) => {
                self.step_records.insert(name.to_owned(), d.to_owned());
            }
            None => {
                self.step_records.remove(name);
            }
        }
        Ok(())
    }
    fn run_step(&mut self, release: Option<&str>, step: &Step) -> Result<(), ActionError> {
        match release {
            None => self.call(&format!("step:{}", step.name)),
            Some(sha) => self.call(&format!("step:{}@{sha}", step.name)),
        }
    }
    fn digest(&mut self) -> Result<String, ActionError> {
        self.digests += 1;
        Ok(artifact(&self.prep_tree))
    }
    fn build_bytes(&mut self) -> Result<u64, ActionError> {
        Ok(1000)
    }
    fn clone_candidate(&mut self, artifact: &str) -> Result<(), ActionError> {
        self.call("clone_candidate")?;
        self.seals.insert(format!("built-{}", self.operation));
        let sha = self.sha.clone();
        self.releases.insert(
            sha,
            Box_ {
                running: true,
                artifact: artifact.into(),
                units: installed().into_iter().map(|u| (u.name, false)).collect(),
                ..Box_::default()
            },
        );
        self.call("seal_deleted")?;
        self.seals.remove(&format!("built-{}", self.operation));
        Ok(())
    }
    fn candidate_access(&mut self, sha: &str) -> Result<(), ActionError> {
        self.call(&format!("candidate_access:{sha}"))
    }
    fn park_preparation(&mut self) -> Result<(), ActionError> {
        self.call("park_preparation")?;
        self.prep = Some(false);
        Ok(())
    }
    fn reawaken(&mut self, sha: &str) -> Result<Vec<Unit>, ActionError> {
        self.call(&format!("reawaken:{sha}"))?;
        self.release(sha).running = true;
        Ok(self.records[sha].units.clone())
    }
    fn resume(&mut self, sha: &str) -> Result<(), ActionError> {
        self.call(&format!("resume:{sha}"))?;
        self.release(sha).running = true;
        Ok(())
    }
    fn ready(&mut self, sha: &str, check_links: bool) -> Result<String, ActionError> {
        self.call(&format!("ready:{sha}:{check_links}"))?;
        self.release(sha).web = true;
        Ok(format!("10.0.0.{}", &sha[1..]))
    }
    fn capture_work(&mut self, sha: &str) -> Result<Vec<UnitState>, ActionError> {
        Ok(self
            .release(sha)
            .units
            .iter()
            .map(|(name, active)| UnitState {
                name: name.clone(),
                active: *active,
                enabled: *active,
            })
            .collect())
    }
    fn public_statuses(&mut self) -> Result<Vec<u16>, ActionError> {
        Ok(vec![if self.upstream.is_none() { 503 } else { 200 }])
    }
    fn route_switch(
        &mut self,
        upstream: Option<&str>,
        live: Option<&str>,
    ) -> Result<(), ActionError> {
        self.call(&format!("route_switch:{}", live.unwrap_or("-")))?;
        self.upstream = upstream.map(str::to_owned);
        self.link = live.map(str::to_owned);
        Ok(())
    }
    fn set_autostart(&mut self, sha: &str, on: bool) -> Result<(), ActionError> {
        self.release(sha).autostart = on;
        Ok(())
    }
    fn stop_work(&mut self, sha: &str, units: &[String]) -> Result<(), ActionError> {
        self.call(&format!("stop_work:{sha}"))?;
        for unit in units {
            if let Some(active) = self.release(sha).units.get_mut(unit) {
                *active = false;
            }
        }
        Ok(())
    }
    fn restore_work(&mut self, sha: &str, units: &[UnitState]) -> Result<(), ActionError> {
        self.call(&format!("restore_work:{sha}"))?;
        for u in units {
            self.release(sha).units.insert(u.name.clone(), u.active);
        }
        Ok(())
    }
    fn enable(&mut self, sha: &str, units: &[Unit]) -> Result<(), ActionError> {
        self.call(&format!("enable:{sha}"))?;
        let r = self.release(sha);
        r.web = true;
        r.web_enabled = true;
        r.autostart = true;
        for u in units.iter().filter(|u| u.running) {
            r.units.insert(u.name.clone(), true);
        }
        Ok(())
    }
    fn disable_web(&mut self, sha: &str) -> Result<(), ActionError> {
        self.call(&format!("disable_web:{sha}"))?;
        self.release(sha).web_enabled = false;
        Ok(())
    }
    fn stop_web(&mut self, sha: &str) -> Result<(), ActionError> {
        self.call(&format!("stop_web:{sha}"))?;
        let r = self.release(sha);
        r.web = false;
        r.web_enabled = false;
        Ok(())
    }
    fn public_probe(&mut self) -> Result<(), ActionError> {
        self.call("public_probe")?;
        let serving = self
            .link
            .clone()
            .is_some_and(|l| self.releases.get(&l).is_some_and(|r| r.web));
        if self.public_down || !serving {
            return Err(ActionError::coded(
                "deployment.not_ready",
                "the public check failed",
            ));
        }
        Ok(())
    }
    fn units_active(&mut self, sha: &str, units: &[Unit]) -> Result<(), ActionError> {
        let r = self.release(sha);
        if units
            .iter()
            .filter(|u| u.running)
            .all(|u| r.active(&u.name))
        {
            Ok(())
        } else {
            Err(ActionError::coded(
                "deployment.not_ready",
                "a unit is inactive",
            ))
        }
    }
    fn units_stable(&mut self, sha: &str, _units: &[Unit]) -> Result<(), ActionError> {
        self.call(&format!("units_stable:{sha}"))?;
        if self.release(sha).unstable {
            return Err(format!("{sha} restarted during stability window (0 -> 1)").into());
        }
        Ok(())
    }
    fn parked(&mut self, sha: &str) -> Result<bool, ActionError> {
        let r = self.release(sha);
        Ok(!r.running && !r.autostart)
    }
    fn running(&mut self, sha: &str) -> Result<bool, ActionError> {
        Ok(self.releases.get(sha).is_some_and(|r| r.running))
    }
    fn retire(&mut self, sha: &str) -> Result<(), ActionError> {
        self.call(&format!("retire:{sha}"))?;
        let r = self.release(sha);
        r.running = false;
        r.autostart = false;
        r.web = false;
        Ok(())
    }
    fn discard(&mut self, sha: &str) -> Result<(), ActionError> {
        self.call(&format!("discard:{sha}"))?;
        if self.releases.get(sha).is_some_and(|r| r.autostart) {
            return Err(invalid("refusing to remove an autostart release"));
        }
        self.releases.remove(sha);
        self.records.remove(sha);
        Ok(())
    }
    fn discard_seal(&mut self, operation: &str) -> Result<(), ActionError> {
        self.call("discard_seal")?;
        self.seals.remove(&format!("built-{operation}"));
        Ok(())
    }
    fn address(&mut self, sha: &str) -> Result<String, ActionError> {
        Ok(format!("10.0.0.{}", &sha[1..]))
    }
    fn artifact(&mut self, sha: &str) -> Result<String, ActionError> {
        Ok(self.release(sha).artifact.clone())
    }
}

fn artifact(sha: &str) -> String {
    format!("sha256:{:0>64}", sha.trim_start_matches('c'))
}

fn steps() -> Vec<Step> {
    ["composer", "migrate"]
        .map(|name| Step {
            name: name.into(),
            command: format!("run {name}"),
            timeout_seconds: 60,
            inputs: vec![],
            required: name != "composer",
        })
        .to_vec()
}

fn plan(m: &mut Fake, op: &str, sha: &str, action: Action) -> Plan {
    m.sha = sha.into();
    m.operation = op.into();
    Plan {
        operation: op.into(),
        action,
        sha: sha.into(),
        expected_live: m.inventory.live.clone(),
        steps: steps(),
        after_steps: Vec::new(),
        digest: format!("digest-{op}"),
    }
}

fn node() -> Fake {
    Fake::default()
}

fn deploy(m: &mut Fake, op: &str, sha: &str) -> Result<Value, ActionError> {
    let p = plan(m, op, sha, Action::Deploy);
    run(m, &p)
}

fn journal(m: &Fake) -> Journal {
    serde_json::from_str(m.journal.as_deref().unwrap()).unwrap()
}

/// The first release of a new Instance: built in preparation, cloned, checked, switched from the 503 answer, verified.
#[test]
fn a_first_deploy_builds_clones_switches_and_parks_preparation() {
    let mut m = node();
    let out = deploy(&mut m, "op1", "c1").unwrap();
    assert_eq!(
        m.calls,
        [
            "wake_preparation",
            "prepare_checkout",
            "step:composer",
            "step:migrate",
            "clone_candidate",
            "seal_deleted",
            "candidate_access:c1",
            "ready:c1:true",
            "route_switch:c1",
            "enable:c1",
            "public_probe",
            "units_stable:c1",
            "save_inventory",
            "park_preparation",
        ]
    );
    assert_eq!(
        m.inventory,
        Inventory {
            live: Some("c1".into()),
            old: None
        }
    );
    assert_eq!(m.upstream.as_deref(), Some("10.0.0.1:8080"));
    assert_eq!(m.prep, Some(false));
    assert!(m.releases["c1"].autostart && m.releases["c1"].work());
    assert!(journal(&m).retired);
    assert_eq!(out["artifact"], artifact("c1"));
    for phase in [
        "build", "clone", "park", "ready", "switch", "public", "retire",
    ] {
        assert_eq!(out["phases"][phase]["state"], "done", "{phase}");
    }
}

/// The second deploy stops the old live's web server (which finishes its requests) before it stops the release, keeps
/// it for rollback, and the third removes the release before that. Nothing waits between the two stops.
#[test]
fn a_later_deploy_drains_and_keeps_the_former_live_and_drops_the_one_before() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.calls.clear();
    let out = deploy(&mut m, "op2", "c2").unwrap();
    assert!(out.get("drain").is_none(), "{out}");
    let at = |c: &str| m.calls.iter().position(|x| x == c).unwrap();
    assert!(at("route_switch:c2") < at("stop_work:c1"));
    assert!(at("stop_work:c1") < at("enable:c2"));
    assert!(at("public_probe") < at("stop_web:c1"));
    assert_eq!(at("stop_web:c1") + 1, at("retire:c1"));
    assert_eq!(
        m.inventory,
        Inventory {
            live: Some("c2".into()),
            old: Some("c1".into())
        }
    );
    let c1 = &m.releases["c1"];
    assert!(!c1.running && !c1.autostart && !c1.work());
    m.calls.clear();
    deploy(&mut m, "op3", "c3").unwrap();
    assert!(m.did("discard:c1"));
    assert!(!m.releases.contains_key("c1"));
    assert_eq!(m.inventory.old.as_deref(), Some("c2"));
}

/// The agent dies after the candidate passed readiness. The resent order continues at the switch: nothing is built,
/// cloned or checked again.
#[test]
fn a_redelivered_deploy_after_an_agent_crash_continues_from_the_last_finished_phase() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.calls.clear();
    m.crash_at = Some("route_switch:c2".into());
    let p = plan(&mut m, "op2", "c2", Action::Deploy);
    assert!(catch_unwind(AssertUnwindSafe(|| run(&mut m, &p))).is_err());
    m.calls.clear();
    run(&mut m, &p).unwrap();
    for done in [
        "wake_preparation",
        "prepare_checkout",
        "step:composer",
        "clone_candidate",
    ] {
        assert!(!m.did(done), "{done} ran again: {:?}", m.calls);
    }
    assert!(
        !m.calls.iter().any(|c| c.starts_with("ready:")),
        "{:?}",
        m.calls
    );
    assert_eq!(m.inventory.live.as_deref(), Some("c2"));
    assert_eq!(m.upstream.as_deref(), Some("10.0.0.2:8080"));
}

/// A step that is not required may fail; a required one stops the build before anything is cloned.
#[test]
fn only_a_required_build_step_stops_the_release() {
    let mut m = node();
    m.fail_at = Some("step:composer".into());
    let out = deploy(&mut m, "op1", "c1").unwrap();
    assert_eq!(out["best_effort_failed"], json!(["composer"]));
    m.fail_at = Some("step:migrate".into());
    let err = deploy(&mut m, "op2", "c2").unwrap_err();
    assert!(
        err.message()
            .starts_with("build: deployment.step_failed: build step 2 (migrate)"),
        "{err}"
    );
    assert!(!m.releases.contains_key("c2"));
    assert_eq!(m.inventory.live.as_deref(), Some("c1"));
}

/// A crash in the second build step: the first step and the checkout are kept, the cut-off step runs again.
#[test]
fn a_crash_in_a_build_step_runs_only_that_step_and_the_rest_again() {
    let mut m = node();
    m.crash_at = Some("step:migrate".into());
    let p = plan(&mut m, "op1", "c1", Action::Deploy);
    assert!(catch_unwind(AssertUnwindSafe(|| run(&mut m, &p))).is_err());
    m.calls.clear();
    run(&mut m, &p).unwrap();
    assert_eq!(
        &m.calls[..3],
        ["wake_preparation", "step:migrate", "clone_candidate"]
    );
    assert_eq!(m.inventory.live.as_deref(), Some("c1"));
}

/// A crash after the web server stopped never stops it again: the resumed retire goes straight to the release's stop.
#[test]
fn a_resumed_retire_stops_the_web_server_once() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.crash_at = Some("retire:c1".into());
    let p = plan(&mut m, "op2", "c2", Action::Deploy);
    assert!(catch_unwind(AssertUnwindSafe(|| run(&mut m, &p))).is_err());
    m.crash_at = None;
    run(&mut m, &p).unwrap();
    let stops = m.calls.iter().filter(|c| *c == "stop_web:c1").count();
    assert_eq!(stops, 1, "{:?}", m.calls);
    assert!(!m.releases["c1"].autostart && !m.releases["c1"].running);
}

/// The build is digested once, in preparation. The candidate is a clone of the sealed snapshot and is never digested
/// again; the artifact it carries is the build's.
#[test]
fn a_deploy_digests_the_build_once() {
    let mut m = node();
    let out = deploy(&mut m, "op1", "c1").unwrap();
    assert_eq!(m.digests, 1);
    assert_eq!(m.releases["c1"].artifact, out["artifact"].as_str().unwrap());
}

/// A candidate that fails readiness never serves: it and its seal go, preparation parks, the live is untouched, and the
/// next Operation deploys normally.
#[test]
fn a_failed_readiness_check_removes_the_candidate_and_keeps_the_live() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.fail_at = Some("ready:c2:true".into());
    let err = deploy(&mut m, "op2", "c2").unwrap_err();
    assert!(
        err.message().starts_with("ready: ready:c2:true broke"),
        "{err}"
    );
    assert!(m.did("discard:c2") && m.did("discard_seal"));
    assert!(!m.releases.contains_key("c2"));
    assert_eq!(m.prep, Some(false));
    assert_eq!(m.link.as_deref(), Some("c1"));
    assert!(m.releases["c1"].web && m.releases["c1"].work());
    assert!(journal(&m).cleaned);
    deploy(&mut m, "op3", "c2").unwrap();
    assert_eq!(m.inventory.live.as_deref(), Some("c2"));
}

/// The public check fails after the switch: the previous live serves and works again, from the same upstream.
#[test]
fn a_failed_public_check_switches_back_to_the_previous_live() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    let before = m.upstream.clone();
    m.fail_at = Some("public_probe".into());
    let err = deploy(&mut m, "op2", "c2").unwrap_err();
    assert!(
        err.message().starts_with("public: public_probe broke"),
        "{err}"
    );
    assert_eq!(m.upstream, before);
    assert_eq!(m.link.as_deref(), Some("c1"));
    let c1 = &m.releases["c1"];
    assert!(c1.web && c1.work() && c1.autostart);
    assert!(!m.releases.contains_key("c2"));
    assert_eq!(
        m.inventory,
        Inventory {
            live: Some("c1".into()),
            old: None
        }
    );
}

/// A failed first switch of a new Instance puts its 503 answer back.
#[test]
fn a_failed_first_switch_restores_the_unavailable_answer() {
    let mut m = node();
    m.fail_at = Some("enable:c1".into());
    let err = deploy(&mut m, "op1", "c1").unwrap_err();
    assert!(
        err.message()
            .contains("deployment.switch_failed: restored the previous selection"),
        "{err}"
    );
    assert_eq!(m.upstream, None);
    assert_eq!(m.link, None);
    assert!(m.releases.is_empty());
}

#[test]
fn a_rollback_serves_the_retained_release_again_and_retains_the_rolled_away_one() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    deploy(&mut m, "op2", "c2").unwrap();
    m.calls.clear();
    let p = plan(&mut m, "op3", "c1", Action::Rollback);
    let out = run(&mut m, &p).unwrap();
    assert_eq!(out["action"], "rollback");
    assert!(m.did("reawaken:c1") && m.did("ready:c1:false") && m.did("retire:c2"));
    assert!(!m.did("wake_preparation") && !m.did("clone_candidate"));
    assert_eq!(
        m.inventory,
        Inventory {
            live: Some("c1".into()),
            old: Some("c2".into())
        }
    );
    assert!(
        m.releases.contains_key("c2"),
        "the rolled-away live stays for rollback"
    );
    assert_eq!(m.upstream.as_deref(), Some("10.0.0.1:8080"));
}

/// The static panel recipe's build steps (the Hub's `presets::static_build_steps`).
fn panel_steps() -> Vec<Step> {
    [
        ("panel-install", "bun install --frozen-lockfile"),
        ("panel-build", "bun run build"),
    ]
    .map(|(name, command)| Step {
        name: name.into(),
        command: command.into(),
        timeout_seconds: 600,
        inputs: vec![],
        required: true,
    })
    .to_vec()
}

fn deploy_panel(m: &mut Fake, op: &str, sha: &str) -> Result<Value, ActionError> {
    let mut p = plan(m, op, sha, Action::Deploy);
    p.steps = panel_steps();
    run(m, &p)
}

/// A panel redeploys on each merged revision: the new build replaces the served one and the previous stays retained.
/// A failed build never reaches a candidate, so the working release keeps serving and can still be rolled back to.
#[test]
fn a_merged_panel_revision_replaces_the_served_build_and_a_failed_build_keeps_the_live() {
    let mut m = node();
    deploy_panel(&mut m, "op1", "c1").unwrap();
    m.calls.clear();
    deploy_panel(&mut m, "op2", "c2").unwrap();
    assert!(m.did("step:panel-install") && m.did("step:panel-build"));
    assert_eq!(m.link.as_deref(), Some("c2"));
    assert_eq!(m.upstream.as_deref(), Some("10.0.0.2:8080"));
    assert_eq!(
        m.inventory,
        Inventory {
            live: Some("c2".into()),
            old: Some("c1".into())
        }
    );

    m.calls.clear();
    m.fail_at = Some("step:panel-build".into());
    let err = deploy_panel(&mut m, "op3", "c3").unwrap_err();
    assert!(
        err.message()
            .starts_with("build: deployment.step_failed: build step 2 (panel-build)"),
        "{err}"
    );
    assert!(!m.did("clone_candidate") && !m.did("route_switch:c3"));
    assert!(!m.releases.contains_key("c3"));
    assert_eq!(m.link.as_deref(), Some("c2"));
    assert_eq!(m.upstream.as_deref(), Some("10.0.0.2:8080"));
    let live = &m.releases["c2"];
    assert!(live.web && live.web_enabled && live.autostart);
    assert_eq!(
        m.inventory,
        Inventory {
            live: Some("c2".into()),
            old: Some("c1".into())
        }
    );

    // The retained build serves again on rollback.
    let p = plan(&mut m, "op4", "c1", Action::Rollback);
    run(&mut m, &p).unwrap();
    assert_eq!(m.link.as_deref(), Some("c1"));
    assert_eq!(m.upstream.as_deref(), Some("10.0.0.1:8080"));
}

#[test]
fn refusals_name_their_code() {
    let mut m = node();
    let p = plan(&mut m, "op1", "c1", Action::Rollback);
    assert!(
        run(&mut m, &p)
            .unwrap_err()
            .message()
            .starts_with("rollback.release_not_retained")
    );
    m.journal = None;
    deploy(&mut m, "op2", "c1").unwrap();
    let err = deploy(&mut m, "op3", "c1").unwrap_err();
    assert!(
        err.message()
            .starts_with("deployment.selection_invalid: the commit is already retained"),
        "{err}"
    );
    // Another input under the same Operation.
    m.journal = None;
    let mut p = plan(&mut m, "op4", "c4", Action::Deploy);
    m.crash_at = Some("clone_candidate".into());
    assert!(catch_unwind(AssertUnwindSafe(|| run(&mut m, &p))).is_err());
    p.digest = "other".into();
    assert!(
        run(&mut m, &p)
            .unwrap_err()
            .message()
            .contains("input changed on retry")
    );
    // A live link that moved under the Hub.
    let mut m = node();
    m.link = Some("c9".into());
    assert!(
        deploy(&mut m, "op1", "c1")
            .unwrap_err()
            .message()
            .contains("live link changed")
    );
}

/// An Operation whose agent died and whose Hub gave up left its journal unfinished: the next one finishes that
/// cleanup first, then deploys.
#[test]
fn a_new_operation_recovers_an_abandoned_one_first() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.crash_at = Some("ready:c2:true".into());
    let p = plan(&mut m, "op2", "c2", Action::Deploy);
    assert!(catch_unwind(AssertUnwindSafe(|| run(&mut m, &p))).is_err());
    assert!(m.releases.contains_key("c2"));
    m.calls.clear();
    let out = deploy(&mut m, "op3", "c3").unwrap();
    assert_eq!(out["phases"]["recover"]["state"], "done");
    assert!(m.did("discard:c2"));
    assert_eq!(m.inventory.live.as_deref(), Some("c3"));
    assert_eq!(m.inventory.old.as_deref(), Some("c1"));
}

/// An agent that died after the candidate clone left that Operation's `built-<operation>` seal: the next Operation's
/// recovery removes that seal, not one named after itself.
#[test]
fn recovery_discards_the_abandoned_operations_seal() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.crash_at = Some("seal_deleted".into());
    let p = plan(&mut m, "op2", "c2", Action::Deploy);
    assert!(catch_unwind(AssertUnwindSafe(|| run(&mut m, &p))).is_err());
    assert!(m.seals.contains("built-op2"));
    let out = deploy(&mut m, "op3", "c3").unwrap();
    assert_eq!(out["phases"]["recover"]["state"], "done");
    assert!(m.seals.is_empty(), "{:?}", m.seals);
}

#[test]
fn readback_checks_the_upstream_against_the_live_address() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    let out = readback(&mut m).unwrap();
    assert_eq!(out["live"], "c1");
    assert_eq!(out["address"], "10.0.0.1");
    m.upstream = Some("10.0.0.9:8080".into());
    assert!(
        readback(&mut m)
            .unwrap_err()
            .message()
            .contains("upstream differs")
    );
}

#[test]
fn readback_rejects_an_upstream_before_the_first_release_is_recorded() {
    let mut m = node();
    assert_eq!(readback(&mut m).unwrap()["live"], Value::Null);
    m.upstream = Some("10.0.0.9:8080".into());
    assert_eq!(
        readback(&mut m).unwrap_err().code(),
        "deployment.selection_invalid"
    );
}

fn after_steps() -> Vec<Step> {
    ["optimize", "warm"]
        .map(|name| Step {
            name: name.into(),
            command: format!("run {name}"),
            timeout_seconds: 60,
            inputs: vec![],
            required: name == "optimize",
        })
        .to_vec()
}

/// After-activation steps run in the new live once the public check passed, before the former live drains.
#[test]
fn after_activation_steps_run_in_the_new_live_after_the_public_check() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.calls.clear();
    m.fail_at = Some("step:warm@c2".into());
    let mut p = plan(&mut m, "op2", "c2", Action::Deploy);
    p.after_steps = after_steps();
    let out = run(&mut m, &p).unwrap();
    let at = |c: &str| m.calls.iter().position(|x| x == c).unwrap();
    assert!(at("save_inventory") < at("step:optimize@c2"));
    assert!(at("step:warm@c2") < at("stop_web:c1"));
    assert_eq!(out["phases"]["after"]["state"], "done");
    assert_eq!(out["best_effort_failed"], json!(["warm"]));
}

/// A failed required after-activation step fails the Operation; the new live keeps serving and the former live retires.
#[test]
fn a_failed_after_activation_step_keeps_the_new_live() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.fail_at = Some("step:optimize@c2".into());
    let mut p = plan(&mut m, "op2", "c2", Action::Deploy);
    p.after_steps = after_steps();
    let err = run(&mut m, &p).unwrap_err();
    assert!(
        err.message().starts_with(
            "after: deployment.step_failed: after-activation step 1 (optimize) failed"
        ),
        "{err}"
    );
    assert!(!m.did("step:warm@c2"));
    assert_eq!(
        m.inventory,
        Inventory {
            live: Some("c2".into()),
            old: Some("c1".into())
        }
    );
    assert!(m.did("retire:c1"));
}

/// An after-activation step a crash cut off ran on traffic: the resent order fails it as interrupted, never twice.
#[test]
fn an_interrupted_after_activation_step_never_runs_again() {
    let mut m = node();
    m.crash_at = Some("step:optimize@c1".into());
    let mut p = plan(&mut m, "op1", "c1", Action::Deploy);
    p.after_steps = after_steps();
    assert!(catch_unwind(AssertUnwindSafe(|| run(&mut m, &p))).is_err());
    m.calls.clear();
    let err = run(&mut m, &p).unwrap_err();
    assert!(
        err.message().contains("(optimize) was interrupted"),
        "{err}"
    );
    assert!(!m.did("step:optimize@c1"));
    assert_eq!(m.inventory.live.as_deref(), Some("c1"));
}

/// A rollback runs no after-activation steps.
#[test]
fn a_rollback_runs_no_after_activation_steps() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    deploy(&mut m, "op2", "c2").unwrap();
    m.calls.clear();
    let mut p = plan(&mut m, "op3", "c1", Action::Rollback);
    p.after_steps = after_steps();
    let out = run(&mut m, &p).unwrap();
    assert!(
        !m.calls.iter().any(|c| c.starts_with("step:")),
        "{:?}",
        m.calls
    );
    assert!(out["phases"].get("after").is_none());
}

/// The agent restarts in the middle of the switch, after the previous live's timers and Processes stopped and before
/// the candidate's started. The resent order finishes the handover: the queue and the enabled timer run only in the new
/// live, the disabled timer nowhere. A rollback cut off the same way moves them back.
#[test]
fn processes_and_timers_follow_the_live_release_across_a_crash_mid_switch() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    assert!(m.releases["c1"].active(QUEUE) && m.releases["c1"].active(TIMER));
    assert!(!m.releases["c1"].active(IDLE_TIMER));
    m.crash_at = Some("enable:c2".into());
    let p = plan(&mut m, "op2", "c2", Action::Deploy);
    assert!(catch_unwind(AssertUnwindSafe(|| run(&mut m, &p))).is_err());
    assert!(
        !m.releases["c1"].work(),
        "the previous live stopped its work"
    );
    assert!(!m.releases["c2"].work(), "the candidate had not started");
    run(&mut m, &p).unwrap();
    let (c1, c2) = (&m.releases["c1"], &m.releases["c2"]);
    assert!(c2.active(QUEUE) && c2.active(TIMER) && !c2.active(IDLE_TIMER));
    assert!(!c1.work() && !c1.running && !c1.autostart);
    assert_eq!(m.link.as_deref(), Some("c2"));

    let p = plan(&mut m, "op3", "c1", Action::Rollback);
    m.crash_at = Some("enable:c1".into());
    assert!(catch_unwind(AssertUnwindSafe(|| run(&mut m, &p))).is_err());
    run(&mut m, &p).unwrap();
    let (c1, c2) = (&m.releases["c1"], &m.releases["c2"]);
    assert!(c1.active(QUEUE) && c1.active(TIMER) && !c1.active(IDLE_TIMER));
    assert!(!c2.work() && !c2.running);
    assert_eq!(m.inventory.old.as_deref(), Some("c2"));
}

/// A switch back after a failed public check gives the previous live its Processes and timers back, as they were.
#[test]
fn a_switch_back_restores_the_previous_lives_timers() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.fail_at = Some("public_probe".into());
    deploy(&mut m, "op2", "c2").unwrap_err();
    let c1 = &m.releases["c1"];
    assert!(c1.active(QUEUE) && c1.active(TIMER) && !c1.active(IDLE_TIMER));
    assert!(!m.releases.contains_key("c2"));
}

/// A deploy whose candidate unit restarts during the stability window switches back to the previous live.
#[test]
fn a_deploy_that_fails_stability_switches_back_to_the_previous_live() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    let before = m.upstream.clone();
    m.fail_at = Some("units_stable:c2".into());
    let err = deploy(&mut m, "op2", "c2").unwrap_err();
    assert!(err.message().contains("deployment.not_ready"), "{err}");
    assert_eq!(m.upstream, before);
    assert_eq!(m.link.as_deref(), Some("c1"));
    assert!(!m.releases.contains_key("c2"));
    assert!(m.did("units_stable:c1"));
}

/// A rollback checks stability on the retained release before publishing inventory; a restart switches back.
#[test]
fn a_rollback_that_fails_stability_switches_back_and_parks_the_retained_release() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    deploy(&mut m, "op2", "c2").unwrap();
    let before = m.upstream.clone();
    m.calls.clear();
    m.fail_at = Some("units_stable:c1".into());
    let p = plan(&mut m, "op3", "c1", Action::Rollback);
    let err = run(&mut m, &p).unwrap_err();
    assert!(err.message().contains("deployment.not_ready"), "{err}");
    assert_eq!(m.upstream, before);
    assert_eq!(m.link.as_deref(), Some("c2"));
    assert_eq!(m.inventory.live.as_deref(), Some("c2"));
    assert!(!m.releases["c1"].running && !m.releases["c1"].autostart);
    assert!(m.did("units_stable:c2"));
}

/// When a rollback's switch-back finds the restored live unstable, it still parks the retained release and fails with
/// `deployment.restore_unstable` (`gw:families/instance/rollback.rs`).
#[test]
fn an_unstable_restore_parks_the_retained_release_and_fails_with_restore_unstable() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    deploy(&mut m, "op2", "c2").unwrap();
    m.calls.clear();
    m.release("c1").unstable = true;
    m.release("c2").unstable = true;
    let p = plan(&mut m, "op3", "c1", Action::Rollback);
    let err = run(&mut m, &p).unwrap_err();
    assert!(
        err.message().contains("deployment.restore_unstable"),
        "{err}"
    );
    assert!(m.did("units_stable:c1"));
    assert!(m.did("units_stable:c2"));
    assert!(
        !m.releases["c1"].running && !m.releases["c1"].autostart,
        "retained release is parked even when restore is unstable"
    );
}

/// Switch-back disables the candidate's web unit without stopping it until Caddy moves back to the previous release,
/// then stops and drains the candidate afterwards (preventing 502s during switch-back).
#[test]
fn switch_back_keeps_candidate_web_serving_until_after_route_switch() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.calls.clear();
    m.fail_at = Some("public_probe".into());
    let err = deploy(&mut m, "op2", "c2").unwrap_err();
    assert!(
        err.message().starts_with("public: public_probe broke"),
        "{err}"
    );
    let at = |c: &str| {
        m.calls
            .iter()
            .position(|x| x == c)
            .unwrap_or_else(|| panic!("missing {c} in {:?}", m.calls))
    };
    assert!(
        at("disable_web:c2") < at("route_switch:c1"),
        "candidate web is disabled before route_switch: {:?}",
        m.calls
    );
    assert!(
        at("route_switch:c1") < at("stop_web:c2"),
        "candidate web must stay running until after Caddy switches back: {:?}",
        m.calls
    );
    assert!(at("stop_web:c2") < at("discard:c2"));
}

/// If restoring the previous release fails during switch-back before Caddy moves back, the candidate keeps
/// serving live traffic instead of returning 502s.
#[test]
fn failed_restore_during_switch_back_leaves_candidate_web_serving() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.calls.clear();
    // Fail public_ready via public_down and fail restore_work of c1 during switch-back before route_switch.
    m.public_down = true;
    m.fail_at = Some("restore_work:c1".into());
    let err = deploy(&mut m, "op2", "c2").unwrap_err();
    assert!(err.message().contains("restore_work:c1 broke"), "{err}");
    assert_eq!(m.link.as_deref(), Some("c2"), "Caddy still points at c2");
    let c2 = &m.releases["c2"];
    assert!(
        c2.web,
        "candidate FrankenPHP must still serve while Caddy points at it"
    );
    assert!(!c2.web_enabled && !c2.autostart);
    assert!(!m.did("stop_web:c2"));
}

/// A rollback switch-back also keeps the retained release serving until Caddy moves back, then drains and retires it.
#[test]
fn rollback_switch_back_drains_retained_release_only_after_route_switch() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    deploy(&mut m, "op2", "c2").unwrap();
    m.calls.clear();
    m.fail_at = Some("units_stable:c1".into());
    let p = plan(&mut m, "op3", "c1", Action::Rollback);
    run(&mut m, &p).unwrap_err();
    let at = |c: &str| {
        m.calls
            .iter()
            .position(|x| x == c)
            .unwrap_or_else(|| panic!("missing {c} in {:?}", m.calls))
    };
    assert!(at("disable_web:c1") < at("route_switch:c2"));
    assert!(at("route_switch:c2") < at("stop_web:c1"));
    assert!(at("stop_web:c1") < at("retire:c1"));
}

/// Parking preparation runs after `after_activation` and is best-effort: a park failure never fails an
/// already-verified deploy, never skips `after_activation`, and never blocks journal retirement.
#[test]
fn park_runs_after_after_activation_and_failure_never_fails_a_verified_release() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.calls.clear();
    m.fail_at = Some("park_preparation".into());
    let mut p = plan(&mut m, "op2", "c2", Action::Deploy);
    p.after_steps = vec![Step {
        name: "warm".into(),
        command: "php artisan optimize".into(),
        required: true,
        timeout_seconds: 60,
        inputs: Vec::new(),
    }];
    let out = run(&mut m, &p).unwrap();
    assert_eq!(out["artifact"], artifact("c2"));
    assert!(journal(&m).retired);
    assert_eq!(m.inventory.live.as_deref(), Some("c2"));
    assert_eq!(m.link.as_deref(), Some("c2"));
    assert!(m.calls.iter().any(|c| c == "step:warm@c2"));
    let at = |s: &str| m.calls.iter().position(|c| c == s).unwrap();
    assert!(at("step:warm@c2") < at("park_preparation"));
    assert!(!m.releases["c1"].running, "previous live still retired");
}

/// A `before_activation` step with `inputs` skips on later deploys when its input OIDs and command are unchanged,
/// reruns when an input OID or command changes, and never caches a failed step.
#[test]
fn before_activation_steps_skip_when_declared_inputs_are_unchanged() {
    let mut m = node();
    m.step_inputs
        .insert("package-lock.json".into(), "oid-lock-1".into());
    let make_plan = |m: &mut Fake, op: &str, sha: &str, install_cmd: &str| {
        let mut p = plan(m, op, sha, Action::Deploy);
        p.steps = vec![
            Step {
                name: "install-js".into(),
                command: install_cmd.into(),
                timeout_seconds: 300,
                inputs: vec!["package-lock.json".into()],
                required: true,
            },
            Step {
                name: "build-assets".into(),
                command: "vp build".into(),
                timeout_seconds: 300,
                inputs: vec![],
                required: true,
            },
        ];
        p
    };

    // Deploy 1: cache miss — both install-js and build-assets run.
    let p1 = make_plan(&mut m, "op1", "c1", "vp install --frozen-lockfile");
    run(&mut m, &p1).unwrap();
    assert!(m.did("step:install-js"));
    assert!(m.did("step:build-assets"));

    // Deploy 2: package-lock.json OID unchanged — install-js skips, build-assets (no inputs) runs.
    m.calls.clear();
    let p2 = make_plan(&mut m, "op2", "c2", "vp install --frozen-lockfile");
    run(&mut m, &p2).unwrap();
    assert!(!m.did("step:install-js"), "unchanged lockfile should skip");
    assert!(m.did("step:build-assets"));

    // Deploy 3: package-lock.json OID changes — install-js runs again.
    m.calls.clear();
    m.step_inputs
        .insert("package-lock.json".into(), "oid-lock-2".into());
    let p3 = make_plan(&mut m, "op3", "c3", "vp install --frozen-lockfile");
    run(&mut m, &p3).unwrap();
    assert!(m.did("step:install-js"), "changed lockfile must rerun");

    // Deploy 4: command changes with same lockfile — install-js runs again.
    m.calls.clear();
    let p4 = make_plan(&mut m, "op4", "c4", "vp install --frozen-lockfile --prod");
    run(&mut m, &p4).unwrap();
    assert!(m.did("step:install-js"), "changed command must rerun");
}

/// The agent dies after the journal recorded `verified` but before `inventory.json` named the new live: the retry
/// retires the former live and writes the inventory, and never switches back.
#[test]
fn a_crash_before_the_inventory_write_retires_and_records_the_new_live() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.crash_at = Some("save_inventory".into());
    let p = plan(&mut m, "op2", "c2", Action::Deploy);
    assert!(catch_unwind(AssertUnwindSafe(|| run(&mut m, &p))).is_err());
    assert!(journal(&m).verified);
    assert_eq!(m.inventory.live.as_deref(), Some("c1"));
    m.calls.clear();
    // The Hub reads the live link back after the failed Operation and admits the next one against it.
    let mut p = plan(&mut m, "op3", "c3", Action::Deploy);
    p.expected_live = Some("c2".into());
    let out = run(&mut m, &p).unwrap();
    assert_eq!(out["phases"]["recover"]["state"], "done");
    assert!(m.did("retire:c1"), "{:?}", m.calls);
    assert!(!m.did("restore_work:c1"), "{:?}", m.calls);
    assert_eq!(
        m.inventory,
        Inventory {
            live: Some("c3".into()),
            old: Some("c2".into())
        }
    );
}

/// A journal left by an agent that saved `inventory.json` (live: the candidate) and died before it recorded
/// `verified`: recovery marks it verified and retires the former live instead of failing the switch-back forever.
#[test]
fn recovery_treats_an_inventory_naming_the_candidate_as_verified() {
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.crash_at = Some("stop_web:c1".into());
    let p = plan(&mut m, "op2", "c2", Action::Deploy);
    assert!(catch_unwind(AssertUnwindSafe(|| run(&mut m, &p))).is_err());
    let mut j = journal(&m);
    j.verified = false;
    j.quiesced = false;
    m.save_journal(&j).unwrap();
    assert_eq!(m.inventory.live.as_deref(), Some("c2"));

    // The same Operation's retry and a later Operation's recovery both retire.
    m.calls.clear();
    run(&mut m, &p).unwrap();
    assert!(journal(&m).verified && journal(&m).retired);
    assert!(m.did("retire:c1"), "{:?}", m.calls);
    assert!(!m.did("restore_work:c1"), "{:?}", m.calls);

    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    m.crash_at = Some("stop_web:c1".into());
    let p = plan(&mut m, "op2", "c2", Action::Deploy);
    assert!(catch_unwind(AssertUnwindSafe(|| run(&mut m, &p))).is_err());
    let mut j = journal(&m);
    j.verified = false;
    j.quiesced = false;
    m.save_journal(&j).unwrap();
    m.calls.clear();
    let out = deploy(&mut m, "op3", "c3").unwrap();
    assert_eq!(out["phases"]["recover"]["state"], "done");
    assert!(m.did("retire:c1"), "{:?}", m.calls);
    assert!(!m.did("restore_work:c1"), "{:?}", m.calls);
    assert!(m.releases.contains_key("c2"));
    assert_eq!(
        m.inventory,
        Inventory {
            live: Some("c3".into()),
            old: Some("c2".into())
        }
    );
}

/// The Hub opens the ports of the release that it is about to bring back before it asks for that, so both retained ones are told.
#[test]
fn a_worker_readback_names_the_services_of_both_releases() {
    use orbit_proto::production::{ExposedService, ExposedServiceKind};

    let service = |port| ExposedService {
        kind: ExposedServiceKind::Ssr,
        unit_name: "orbit-process-1-ssr.service".into(),
        listen_ip: [192, 168, 6, 10].into(),
        host_port: port,
        container_port: 13_714,
        web_peer_ip: Some([192, 168, 6, 12].into()),
    };
    let mut m = node();
    deploy(&mut m, "op1", "c1").unwrap();
    let mut old = m.records["c1"].clone();
    old.exposed_services = vec![service(20_002)];
    m.records.insert("c0".into(), old);
    m.inventory.old = Some("c0".into());
    let live = m.records.get_mut("c1").unwrap();
    live.exposed_services = vec![service(20_003)];
    let out = worker_readback(&mut m).unwrap();
    assert_eq!((&out["live"], &out["old"]), (&json!("c1"), &json!("c0")));
    assert_eq!(out["exposed_services"], json!([service(20_003)]));
    assert_eq!(out["old_exposed_services"], json!([service(20_002)]));

    m.inventory.old = None;
    assert_eq!(
        worker_readback(&mut m).unwrap()["old_exposed_services"],
        json!([])
    );
    m.link = Some("c9".into());
    let changed = worker_readback(&mut m).unwrap_err();
    assert_eq!(changed.code(), "deployment.selection_invalid");
}
