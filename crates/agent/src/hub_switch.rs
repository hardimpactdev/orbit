//! The Technician's offline staged switch of its hub endpoints (NATS broker and WireGuard hub).
//!
//! Moving the broker or the VPN hub cuts the live NATS order channel, so nothing here needs it. The Hub-dispatched
//! [`HubSwitchPrepare`] is persisted with the prior known-good endpoints to its own root-owned state file
//! (`hub-switch.json` in the agent's state folder, written whole by `orbit-atomic-file`) before any endpoint changes.
//! Every later step re-reads that file, checks it is bound to the same Operation and step, and persists the next
//! phase before it touches an endpoint; a replay of a step already taken has no effect. When the deadline passes, the
//! clock is uncertain, or the destination broker cannot be reached, the switch rolls back to the prior endpoints
//! locally.
//!
//! On start, an active switch decides the NATS URL ([`startup`]); with none, `ORBIT_NATS_URL` stays in effect.
//! Confirmation hands the destination over to the bootstrap configuration, which the relocation playbook rewrites
//! before it confirms.

// The Hub's prepare, switch and confirm orders arrive with the relocation playbooks (3J, 3J-4); until then only the
// startup recovery and the deadline watch run in the daemon.
#![cfg_attr(not(test), allow(dead_code))]

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use orbit_proto::hub_switch::{
    HubEndpoints, HubSwitchError, HubSwitchPhase, HubSwitchPrepare, HubSwitchState, HubSwitchStep,
    RollbackReason,
};

/// The state file's name in the agent's state folder.
pub const STATE_FILE: &str = "hub-switch.json";

/// The state file holds an authorization: only its owner (root) may read or write it.
const STATE_MODE: u32 = 0o600;

/// The persisted staged switch.
#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The store in the agent's state folder.
    pub fn in_state_dir(state: impl AsRef<Path>) -> Self {
        Self::new(state.as_ref().join(STATE_FILE))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The persisted switch, `None` when there is none.
    ///
    /// # Errors
    ///
    /// The file cannot be read, parsed, or is inconsistent.
    pub fn load(&self) -> anyhow::Result<Option<HubSwitchState>> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| format!("read {}", self.path.display()));
            }
        };
        let state: HubSwitchState = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse {}", self.path.display()))?;
        state
            .validate()
            .with_context(|| format!("check {}", self.path.display()))?;
        Ok(Some(state))
    }

    fn save(&self, state: &HubSwitchState) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec_pretty(state).context("encode the hub switch state")?;
        orbit_atomic_file::publish_file(&self.path, &bytes, STATE_MODE)
            .with_context(|| format!("write {}", self.path.display()))
    }
}

/// Where endpoint settings are applied. Applying sets the endpoints to the given values, so applying the same ones
/// again changes nothing; it must leave every other setting alone.
pub trait Endpoints {
    /// Puts `target` in effect.
    ///
    /// # Errors
    ///
    /// The endpoints could not be applied.
    fn apply(&mut self, target: &HubEndpoints) -> anyhow::Result<()>;
}

/// The daemon's endpoints at start: the NATS URL it connects to. The VPN hub fields travel with the switch; moving
/// the WireGuard peer belongs to the VPN relocation playbook.
#[derive(Debug, Default)]
pub struct BrokerTarget {
    pub nats_url: Option<String>,
}

impl Endpoints for BrokerTarget {
    fn apply(&mut self, target: &HubEndpoints) -> anyhow::Result<()> {
        self.nats_url = Some(target.nats_url.clone());
        Ok(())
    }
}

/// What a step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub phase: HubSwitchPhase,
    /// The one configuration in effect after the step.
    pub effective: HubEndpoints,
    /// The step had already been taken: nothing was written or applied.
    pub replay: bool,
}

impl Outcome {
    fn of(state: &HubSwitchState, replay: bool) -> Self {
        Self {
            phase: state.phase,
            effective: state.effective().clone(),
            replay,
        }
    }
}

/// The staged switch over a store and the endpoints it moves.
pub struct Stager<E> {
    store: Store,
    endpoints: E,
}

impl<E: Endpoints> Stager<E> {
    pub fn new(store: Store, endpoints: E) -> Self {
        Self { store, endpoints }
    }

    pub fn endpoints(&self) -> &E {
        &self.endpoints
    }

    /// Persists the Hub's authorization with the `current` endpoints as the prior known-good configuration. Nothing
    /// is applied. The same prepare again is a replay; another step while one is active is refused.
    ///
    /// # Errors
    ///
    /// The prepare is invalid at `now`, conflicts with the persisted switch, or cannot be persisted.
    pub fn prepare(
        &mut self,
        prepare: HubSwitchPrepare,
        current: &HubEndpoints,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Outcome> {
        if let Some(existing) = self.store.load()? {
            if existing.step() == prepare.step() {
                if existing.prepare != prepare {
                    return Err(HubSwitchError::ConflictingReplay.into());
                }
                return Ok(Outcome::of(&existing, true));
            }
            if existing.is_active() {
                existing.check_step(&prepare.step())?;
            }
        }
        prepare.validate(now)?;
        current.validate()?;
        let state = HubSwitchState::new(prepare, current.clone(), now);
        self.store.save(&state)?;
        Ok(Outcome::of(&state, false))
    }

    /// Switches to the prepared destination while it is authorized, persisting the switch first. An expired or
    /// uncertain authorization rolls back instead.
    ///
    /// # Errors
    ///
    /// No matching switch, it rolled back (now or before), or persisting or applying failed (which rolls back).
    pub fn switch(&mut self, step: &HubSwitchStep, now: DateTime<Utc>) -> anyhow::Result<Outcome> {
        let mut state = self.matching(step)?;
        match state.phase {
            HubSwitchPhase::Switched | HubSwitchPhase::Confirmed => {
                return Ok(Outcome::of(&state, true));
            }
            HubSwitchPhase::RolledBack => return Err(rolled_back(&state).into()),
            HubSwitchPhase::Prepared => {}
        }
        if let Some(reason) = state.permission(now).rollback_reason() {
            self.roll_back(state, reason)?;
            return Err(HubSwitchError::RolledBack(reason).into());
        }
        state.observe(now);
        state.phase = HubSwitchPhase::Switched;
        self.store.save(&state)?;
        if let Err(err) = self.endpoints.apply(&state.prepare.destination) {
            tracing::warn!(%err, "apply the hub switch destination; rolling back");
            self.roll_back(state, RollbackReason::ApplyFailed)?;
            return Err(err.context("apply the hub switch destination"));
        }
        Ok(Outcome::of(&state, false))
    }

    /// Confirms the switch while it is authorized; the destination then stays. An expired or uncertain authorization
    /// rolls back instead.
    ///
    /// # Errors
    ///
    /// No matching switch, it has not switched, it rolled back (now or before), or persisting failed.
    pub fn confirm(&mut self, step: &HubSwitchStep, now: DateTime<Utc>) -> anyhow::Result<Outcome> {
        let mut state = self.matching(step)?;
        match state.phase {
            HubSwitchPhase::Confirmed => return Ok(Outcome::of(&state, true)),
            HubSwitchPhase::RolledBack => return Err(rolled_back(&state).into()),
            HubSwitchPhase::Prepared => return Err(HubSwitchError::NotSwitched.into()),
            HubSwitchPhase::Switched => {}
        }
        if let Some(reason) = state.permission(now).rollback_reason() {
            self.roll_back(state, reason)?;
            return Err(HubSwitchError::RolledBack(reason).into());
        }
        state.observe(now);
        state.phase = HubSwitchPhase::Confirmed;
        self.store.save(&state)?;
        Ok(Outcome::of(&state, false))
    }

    /// Rolls the switch back to the prior endpoints for `reason`.
    ///
    /// # Errors
    ///
    /// No matching switch, it was confirmed, or persisting or applying failed.
    pub fn rollback(
        &mut self,
        step: &HubSwitchStep,
        reason: RollbackReason,
    ) -> anyhow::Result<Outcome> {
        let state = self.matching(step)?;
        match state.phase {
            HubSwitchPhase::Confirmed => Err(HubSwitchError::AlreadyConfirmed.into()),
            HubSwitchPhase::RolledBack => Ok(Outcome::of(&state, true)),
            HubSwitchPhase::Prepared | HubSwitchPhase::Switched => self.roll_back(state, reason),
        }
    }

    /// The destination broker could not be reached: a switched, unconfirmed switch rolls back. Needs no broker.
    ///
    /// # Errors
    ///
    /// Reading, persisting or applying failed.
    pub fn broker_unreachable(&mut self) -> anyhow::Result<Option<Outcome>> {
        match self.store.load()? {
            Some(state) if state.phase == HubSwitchPhase::Switched => self
                .roll_back(state, RollbackReason::BrokerUnreachable)
                .map(Some),
            _ => Ok(None),
        }
    }

    /// Checks an active switch's authorization at `now`: rolls back when it ended, otherwise records `now` as
    /// observed so a clock that later goes back is caught. Answers the rollback, if any.
    ///
    /// # Errors
    ///
    /// Reading, persisting or applying failed.
    pub fn enforce(&mut self, now: DateTime<Utc>) -> anyhow::Result<Option<Outcome>> {
        let Some(mut state) = self.store.load()?.filter(HubSwitchState::is_active) else {
            return Ok(None);
        };
        if let Some(reason) = state.permission(now).rollback_reason() {
            return self.roll_back(state, reason).map(Some);
        }
        if now > state.observed_at {
            state.observe(now);
            self.store.save(&state)?;
        }
        Ok(None)
    }

    /// Settles the persisted switch after a start or crash, with no broker: an ended authorization rolls back, and a
    /// switch persisted as switched has its destination applied again (a crash may have come between persisting and
    /// applying). Answers the state afterwards.
    ///
    /// # Errors
    ///
    /// Reading, persisting or applying failed.
    pub fn recover(&mut self, now: DateTime<Utc>) -> anyhow::Result<Option<HubSwitchState>> {
        self.enforce(now)?;
        let Some(state) = self.store.load()? else {
            return Ok(None);
        };
        if state.phase == HubSwitchPhase::Switched
            && let Err(err) = self.endpoints.apply(&state.prepare.destination)
        {
            tracing::warn!(%err, "apply the hub switch destination again; rolling back");
            self.roll_back(state, RollbackReason::ApplyFailed)?;
            return self.store.load();
        }
        Ok(Some(state))
    }

    fn matching(&self, step: &HubSwitchStep) -> anyhow::Result<HubSwitchState> {
        let state = self.store.load()?.ok_or(HubSwitchError::NotPrepared)?;
        state.check_step(step)?;
        Ok(state)
    }

    /// Persists the rollback, then applies the prior endpoints.
    fn roll_back(
        &mut self,
        mut state: HubSwitchState,
        reason: RollbackReason,
    ) -> anyhow::Result<Outcome> {
        let switched = state.phase == HubSwitchPhase::Switched;
        state.phase = HubSwitchPhase::RolledBack;
        state.rollback_reason = Some(reason);
        self.store.save(&state)?;
        tracing::warn!(
            operation = %state.prepare.operation_id,
            step = %state.prepare.step_id,
            ?reason,
            "hub switch rolled back to the prior endpoints"
        );
        // A switch that never left the prior endpoints has nothing to undo.
        if switched {
            self.endpoints
                .apply(&state.prior)
                .context("apply the prior hub endpoints")?;
        }
        Ok(Outcome::of(&state, false))
    }
}

fn rolled_back(state: &HubSwitchState) -> HubSwitchError {
    HubSwitchError::RolledBack(state.rollback_reason.unwrap_or(RollbackReason::Requested))
}

/// The NATS URL to connect to: an active switch's effective broker, otherwise `bootstrap` (`ORBIT_NATS_URL`).
pub fn effective_nats_url<'a>(bootstrap: &'a str, state: Option<&'a HubSwitchState>) -> &'a str {
    match state.filter(|state| state.is_active()) {
        Some(state) => &state.effective().nats_url,
        None => bootstrap,
    }
}

/// The daemon's start: the switch settled by [`Stager::recover`] and the NATS URL to connect to.
#[derive(Debug)]
pub struct Startup {
    pub nats_url: String,
    /// The switch still active after recovery.
    pub active: Option<HubSwitchState>,
}

/// Settles the persisted switch in `store` at `now` and picks the NATS URL, with `bootstrap` as `ORBIT_NATS_URL`.
///
/// # Errors
///
/// The state file is unreadable or inconsistent, or persisting failed.
pub fn startup(store: &Store, bootstrap: &str, now: DateTime<Utc>) -> anyhow::Result<Startup> {
    let mut stager = Stager::new(store.clone(), BrokerTarget::default());
    let state = stager.recover(now)?;
    let nats_url = effective_nats_url(bootstrap, state.as_ref()).to_owned();
    Ok(Startup {
        nats_url,
        active: state.filter(HubSwitchState::is_active),
    })
}

/// Checks the persisted switch every `period`, and an active one also at its deadline, so a switch that becomes
/// active while the daemon runs is enforced too. Ends with an error only when a switch rolled back, so the daemon
/// restarts on the prior endpoints. An unreadable or inconsistent state file is logged and checked again on the next
/// period, as at start: it never ends the watch, which would take the node off the order channel.
pub async fn watch(store: Store, period: std::time::Duration) -> anyhow::Result<()> {
    let mut stager = Stager::new(store, BrokerTarget::default());
    let mut last_error = None;
    let mut report = |result: anyhow::Result<()>| match result {
        Ok(()) => last_error = None,
        Err(err) => {
            let err = format!("{err:#}");
            if last_error.as_ref() != Some(&err) {
                tracing::error!(%err, "check the hub switch state; checking again");
                last_error = Some(err);
            }
        }
    };
    loop {
        let wait = match stager.store.load() {
            Ok(state) => {
                report(Ok(()));
                state
                    .filter(HubSwitchState::is_active)
                    .map_or(period, |state| {
                        let until = (state.prepare.deadline - Utc::now()).to_std();
                        until.unwrap_or_default().min(period)
                    })
            }
            Err(err) => {
                report(Err(err));
                period
            }
        };
        tokio::time::sleep(wait).await;
        match stager.enforce(Utc::now()) {
            Ok(Some(outcome)) => anyhow::bail!(
                "the hub switch rolled back; restart on the prior NATS broker {}",
                outcome.effective.nats_url
            ),
            Ok(None) => report(Ok(())),
            Err(err) => report(Err(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::Duration;
    use orbit_proto::hub_switch::Permission;
    use uuid::Uuid;

    use super::*;

    const PRIOR: &str = "nats://10.9.0.1:4222";
    const DEST: &str = "nats://10.9.0.2:4222";

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap() + Duration::seconds(seconds)
    }

    fn prior() -> HubEndpoints {
        HubEndpoints::nats(PRIOR)
    }

    fn prepare() -> HubSwitchPrepare {
        HubSwitchPrepare {
            operation_id: Uuid::from_u128(42),
            step_id: "relocate-nats".into(),
            destination: HubEndpoints {
                nats_url: DEST.into(),
                vpn_hub_endpoint: Some("203.0.113.9:51820".into()),
                vpn_hub_public_key: Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into()),
            },
            deadline: at(300),
        }
    }

    fn step() -> HubSwitchStep {
        prepare().step()
    }

    /// Isolated synthetic node settings in a file: the hub endpoints plus unrelated DNS and node settings, so a test
    /// sees every applied change and that nothing else moved. Applying the settings already in effect writes nothing.
    struct Synthetic {
        path: PathBuf,
        writes: usize,
        fail: bool,
    }

    impl Synthetic {
        fn create(path: PathBuf) -> Self {
            let settings = BTreeMap::from([
                ("dns".to_owned(), "10.9.0.53".to_owned()),
                ("nats_url".to_owned(), PRIOR.to_owned()),
                ("node".to_owned(), "beast".to_owned()),
            ]);
            std::fs::write(&path, serde_json::to_vec(&settings).unwrap()).unwrap();
            Self::open(path)
        }

        fn open(path: PathBuf) -> Self {
            Self {
                path,
                writes: 0,
                fail: false,
            }
        }

        fn settings(&self) -> BTreeMap<String, String> {
            serde_json::from_slice(&std::fs::read(&self.path).unwrap()).unwrap()
        }

        fn nats_url(&self) -> String {
            self.settings()["nats_url"].clone()
        }

        fn unrelated(&self) -> (String, String) {
            let s = self.settings();
            (s["dns"].clone(), s["node"].clone())
        }
    }

    impl Endpoints for Synthetic {
        fn apply(&mut self, target: &HubEndpoints) -> anyhow::Result<()> {
            anyhow::ensure!(!self.fail, "synthetic apply failure");
            let mut settings = self.settings();
            let mut put = |key: &str, value: Option<&String>| {
                let before = settings.get(key).cloned();
                match value {
                    Some(v) => settings.insert(key.to_owned(), v.clone()),
                    None => settings.remove(key),
                };
                before.as_ref() != settings.get(key)
            };
            let changed = [
                put("nats_url", Some(&target.nats_url)),
                put("vpn_hub_endpoint", target.vpn_hub_endpoint.as_ref()),
                put("vpn_hub_public_key", target.vpn_hub_public_key.as_ref()),
            ]
            .contains(&true);
            if changed {
                self.writes += 1;
                std::fs::write(&self.path, serde_json::to_vec(&settings).unwrap())?;
            }
            Ok(())
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        store: Store,
        settings: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::in_state_dir(dir.path());
            let settings = dir.path().join("settings.json");
            Synthetic::create(settings.clone());
            Self {
                _dir: dir,
                store,
                settings,
            }
        }

        /// A fresh process: a new stager over the same files, as after a crash or restart.
        fn stager(&self) -> Stager<Synthetic> {
            Stager::new(self.store.clone(), Synthetic::open(self.settings.clone()))
        }

        fn phase(&self) -> Option<HubSwitchPhase> {
            self.store.load().unwrap().map(|s| s.phase)
        }
    }

    fn refusal(err: &anyhow::Error) -> &HubSwitchError {
        err.downcast_ref::<HubSwitchError>()
            .expect("a typed refusal")
    }

    /// One effective configuration: the applied settings, the state's effective endpoints and the URL a start
    /// would pick agree; unrelated settings never move.
    fn assert_one_effective(fx: &Fixture, expected: &str) {
        let synthetic = Synthetic::open(fx.settings.clone());
        assert_eq!(synthetic.nats_url(), expected);
        assert_eq!(synthetic.unrelated(), ("10.9.0.53".into(), "beast".into()));
        let state = fx.store.load().unwrap();
        if let Some(state) = state.as_ref().filter(|s| s.is_active()) {
            assert_eq!(state.effective().nats_url, expected);
        }
        let bootstrap_after_confirm = match state.as_ref().map(|s| s.phase) {
            Some(HubSwitchPhase::Confirmed) => DEST,
            _ => PRIOR,
        };
        assert_eq!(
            effective_nats_url(bootstrap_after_confirm, state.as_ref()),
            expected
        );
    }

    #[test]
    fn hub_switch_successful_confirmation() {
        let fx = Fixture::new();
        let mut stager = fx.stager();
        let prepared = stager.prepare(prepare(), &prior(), at(0)).unwrap();
        assert_eq!(
            (prepared.phase, prepared.replay),
            (HubSwitchPhase::Prepared, false)
        );
        // Persisted before any endpoint moved.
        assert_eq!(fx.phase(), Some(HubSwitchPhase::Prepared));
        assert_eq!(stager.endpoints().writes, 0);

        let switched = stager.switch(&step(), at(10)).unwrap();
        assert_eq!(switched.effective, prepare().destination);
        let confirmed = stager.confirm(&step(), at(20)).unwrap();
        assert_eq!(confirmed.phase, HubSwitchPhase::Confirmed);
        assert_eq!(stager.endpoints().writes, 1);
        // A confirmed switch outlives its deadline and never rolls back.
        assert_eq!(stager.enforce(at(1000)).unwrap(), None);
        assert_eq!(
            refusal(
                &stager
                    .rollback(&step(), RollbackReason::Requested)
                    .unwrap_err()
            ),
            &HubSwitchError::AlreadyConfirmed
        );
        assert_one_effective(&fx, DEST);
    }

    #[test]
    fn hub_switch_interruption_before_switch() {
        let fx = Fixture::new();
        fx.stager().prepare(prepare(), &prior(), at(0)).unwrap();
        // Crash; the new process recovers with the broker down and nothing was switched.
        let mut stager = fx.stager();
        let state = stager.recover(at(30)).unwrap().unwrap();
        assert_eq!(state.phase, HubSwitchPhase::Prepared);
        assert_eq!(stager.endpoints().writes, 0);
        assert_eq!(effective_nats_url(PRIOR, Some(&state)), PRIOR);
        assert_one_effective(&fx, PRIOR);
        // The authorization still holds after the restart, and only until its deadline.
        stager.switch(&step(), at(40)).unwrap();
        assert_one_effective(&fx, DEST);
    }

    #[test]
    fn hub_switch_interruption_after_switch_before_confirm() {
        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        stager.switch(&step(), at(10)).unwrap();
        drop(stager);
        // Restart within the deadline: the switch stays in effect and can still be confirmed.
        let mut stager = fx.stager();
        let state = stager.recover(at(20)).unwrap().unwrap();
        assert_eq!(state.phase, HubSwitchPhase::Switched);
        assert_eq!(
            stager.endpoints().writes,
            0,
            "re-applying the destination changes nothing"
        );
        assert_one_effective(&fx, DEST);
        stager.confirm(&step(), at(30)).unwrap();
        assert_one_effective(&fx, DEST);
    }

    #[test]
    fn hub_switch_crash_between_persist_and_apply_reapplies_destination() {
        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        // The switch was persisted, then the process died before the endpoint changed.
        let mut state = fx.store.load().unwrap().unwrap();
        state.phase = HubSwitchPhase::Switched;
        fx.store.save(&state).unwrap();
        assert_eq!(Synthetic::open(fx.settings.clone()).nats_url(), PRIOR);
        let mut stager = fx.stager();
        stager.recover(at(20)).unwrap();
        assert_eq!(stager.endpoints().writes, 1);
        assert_one_effective(&fx, DEST);
    }

    #[test]
    fn hub_switch_deadline_expiry_rolls_back_automatically() {
        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        stager.switch(&step(), at(10)).unwrap();
        assert_eq!(stager.enforce(at(299)).unwrap(), None);
        let rolled = stager.enforce(at(300)).unwrap().unwrap();
        assert_eq!(rolled.phase, HubSwitchPhase::RolledBack);
        assert_eq!(rolled.effective, prior());
        assert_eq!(
            fx.store.load().unwrap().unwrap().rollback_reason,
            Some(RollbackReason::DeadlineExpired)
        );
        // A late confirmation does not revive it, and a replayed prepare does not extend it.
        assert_eq!(
            refusal(&stager.confirm(&step(), at(301)).unwrap_err()),
            &HubSwitchError::RolledBack(RollbackReason::DeadlineExpired)
        );
        assert!(stager.prepare(prepare(), &prior(), at(301)).unwrap().replay);
        assert_eq!(
            refusal(&stager.switch(&step(), at(302)).unwrap_err()),
            &HubSwitchError::RolledBack(RollbackReason::DeadlineExpired)
        );
        assert_eq!(stager.endpoints().writes, 2);
        assert_one_effective(&fx, PRIOR);
    }

    #[test]
    fn hub_switch_late_switch_or_confirm_rolls_back() {
        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        assert_eq!(
            refusal(&stager.switch(&step(), at(300)).unwrap_err()),
            &HubSwitchError::RolledBack(RollbackReason::DeadlineExpired)
        );
        assert_eq!(stager.endpoints().writes, 0);
        assert_one_effective(&fx, PRIOR);

        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        stager.switch(&step(), at(10)).unwrap();
        assert_eq!(
            refusal(&stager.confirm(&step(), at(400)).unwrap_err()),
            &HubSwitchError::RolledBack(RollbackReason::DeadlineExpired)
        );
        assert_one_effective(&fx, PRIOR);
    }

    #[test]
    fn hub_switch_uncertain_clock_never_extends_permission() {
        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        stager.switch(&step(), at(100)).unwrap();
        assert_eq!(stager.enforce(at(200)).unwrap(), None);
        drop(stager);
        // After a restart the clock reads earlier than already observed: roll back rather than trust it.
        let mut stager = fx.stager();
        let state = stager.recover(at(150)).unwrap().unwrap();
        assert_eq!(state.phase, HubSwitchPhase::RolledBack);
        assert_eq!(state.rollback_reason, Some(RollbackReason::ClockUncertain));
        assert_eq!(state.permission(at(150)), Permission::ClockUncertain);
        assert_one_effective(&fx, PRIOR);
    }

    #[test]
    fn hub_switch_rejects_mismatched_operation_and_step() {
        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        let other_operation = HubSwitchStep {
            operation_id: Uuid::from_u128(43),
            ..step()
        };
        let other_step = HubSwitchStep {
            step_id: "relocate-vpn".into(),
            ..step()
        };
        for (bad, expected) in [
            (&other_operation, HubSwitchError::OperationMismatch),
            (&other_step, HubSwitchError::StepMismatch),
        ] {
            assert_eq!(refusal(&stager.switch(bad, at(10)).unwrap_err()), &expected);
            assert_eq!(
                refusal(&stager.confirm(bad, at(10)).unwrap_err()),
                &expected
            );
            assert_eq!(
                refusal(&stager.rollback(bad, RollbackReason::Requested).unwrap_err()),
                &expected
            );
        }
        // Another step cannot replace the active one.
        let competing = HubSwitchPrepare {
            step_id: "relocate-vpn".into(),
            ..prepare()
        };
        assert_eq!(
            refusal(
                &stager
                    .prepare(competing.clone(), &prior(), at(10))
                    .unwrap_err()
            ),
            &HubSwitchError::StepMismatch
        );
        // Without a prepared switch every step is refused.
        let empty = Fixture::new();
        assert_eq!(
            refusal(&empty.stager().switch(&step(), at(0)).unwrap_err()),
            &HubSwitchError::NotPrepared
        );
        assert_eq!(stager.endpoints().writes, 0);
        assert_eq!(fx.store.load().unwrap().unwrap().prepare, prepare());
        assert_one_effective(&fx, PRIOR);
        // Once the active switch ended, a new step may be prepared.
        stager.rollback(&step(), RollbackReason::Requested).unwrap();
        stager.prepare(competing, &prior(), at(20)).unwrap();
        assert_eq!(fx.phase(), Some(HubSwitchPhase::Prepared));
    }

    #[test]
    fn hub_switch_duplicate_replay_is_idempotent() {
        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        let before = std::fs::read(fx.store.path()).unwrap();
        assert!(stager.prepare(prepare(), &prior(), at(5)).unwrap().replay);
        assert_eq!(
            std::fs::read(fx.store.path()).unwrap(),
            before,
            "a replay writes nothing"
        );
        // The same step with another payload is a conflict, not a replay.
        let changed = HubSwitchPrepare {
            deadline: at(600),
            ..prepare()
        };
        assert_eq!(
            refusal(&stager.prepare(changed, &prior(), at(5)).unwrap_err()),
            &HubSwitchError::ConflictingReplay
        );
        assert!(!stager.switch(&step(), at(10)).unwrap().replay);
        assert!(stager.switch(&step(), at(11)).unwrap().replay);
        drop(stager);
        let mut stager = fx.stager();
        assert!(stager.switch(&step(), at(12)).unwrap().replay);
        assert!(!stager.confirm(&step(), at(13)).unwrap().replay);
        assert!(stager.confirm(&step(), at(14)).unwrap().replay);
        assert!(stager.switch(&step(), at(15)).unwrap().replay);
        assert!(stager.prepare(prepare(), &prior(), at(16)).unwrap().replay);
        // Zero duplicate effects: the destination was applied once across every replay.
        assert_eq!(stager.endpoints().writes, 0);
        assert_eq!(Synthetic::open(fx.settings.clone()).nats_url(), DEST);
        assert_one_effective(&fx, DEST);

        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        stager.switch(&step(), at(10)).unwrap();
        assert!(
            !stager
                .rollback(&step(), RollbackReason::Requested)
                .unwrap()
                .replay
        );
        assert!(
            stager
                .rollback(&step(), RollbackReason::Requested)
                .unwrap()
                .replay
        );
        assert_eq!(stager.endpoints().writes, 2);
        assert_one_effective(&fx, PRIOR);
    }

    #[test]
    fn hub_switch_nats_url_precedence_across_restart() {
        let fx = Fixture::new();
        // No switch: ORBIT_NATS_URL decides, and nothing is written.
        let start = startup(&fx.store, PRIOR, at(0)).unwrap();
        assert_eq!(
            (start.nats_url.as_str(), start.active.is_none()),
            (PRIOR, true)
        );
        assert!(!fx.store.path().exists());

        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        let start = startup(&fx.store, PRIOR, at(5)).unwrap();
        assert_eq!(start.nats_url, PRIOR, "a prepared switch has not moved yet");
        stager.switch(&step(), at(10)).unwrap();
        // An active switch wins over the bootstrap URL at every restart while it is authorized.
        for now in [20, 100, 299] {
            let start = startup(&fx.store, PRIOR, at(now)).unwrap();
            assert_eq!(start.nats_url, DEST);
            assert!(start.active.is_some());
        }
        // Past the deadline, a restart rolls back and ORBIT_NATS_URL decides again.
        let start = startup(&fx.store, PRIOR, at(300)).unwrap();
        assert_eq!(
            (start.nats_url.as_str(), start.active.is_none()),
            (PRIOR, true)
        );
        assert_eq!(fx.phase(), Some(HubSwitchPhase::RolledBack));
        let start = startup(&fx.store, PRIOR, at(10_000)).unwrap();
        assert_eq!(start.nats_url, PRIOR);

        // After confirmation the switch is no longer active: the bootstrap URL, rewritten by the playbook, decides.
        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        stager.switch(&step(), at(10)).unwrap();
        stager.confirm(&step(), at(20)).unwrap();
        let start = startup(&fx.store, DEST, at(30)).unwrap();
        assert_eq!(
            (start.nats_url.as_str(), start.active.is_none()),
            (DEST, true)
        );
    }

    #[test]
    fn hub_switch_crash_restart_recovery_with_broker_down_throughout() {
        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        stager.switch(&step(), at(10)).unwrap();
        drop(stager);
        // The destination broker never answers: each start picks it, fails to connect, and restarts, until the
        // deadline rolls back; all of it local, with no confirmation ever arriving.
        for now in [30, 90, 200] {
            let mut stager = fx.stager();
            let state = stager.recover(at(now)).unwrap().unwrap();
            assert_eq!(effective_nats_url(PRIOR, Some(&state)), DEST);
        }
        let mut stager = fx.stager();
        let state = stager.recover(at(301)).unwrap().unwrap();
        assert_eq!(state.phase, HubSwitchPhase::RolledBack);
        assert_eq!(
            stager.endpoints().writes,
            1,
            "the prior endpoints applied once"
        );
        drop(stager);
        // More restarts settle nothing further.
        for now in [302, 5000] {
            let mut stager = fx.stager();
            stager.recover(at(now)).unwrap();
            assert_eq!(stager.endpoints().writes, 0);
        }
        assert_one_effective(&fx, PRIOR);
    }

    #[test]
    fn hub_switch_unreachable_broker_rolls_back_without_broker() {
        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        assert_eq!(
            stager.broker_unreachable().unwrap(),
            None,
            "nothing switched yet"
        );
        stager.switch(&step(), at(10)).unwrap();
        let rolled = stager.broker_unreachable().unwrap().unwrap();
        assert_eq!(rolled.effective, prior());
        assert_eq!(
            fx.store.load().unwrap().unwrap().rollback_reason,
            Some(RollbackReason::BrokerUnreachable)
        );
        assert_eq!(stager.broker_unreachable().unwrap(), None);
        assert_eq!(startup(&fx.store, PRIOR, at(20)).unwrap().nats_url, PRIOR);
        assert_one_effective(&fx, PRIOR);
    }

    #[test]
    fn hub_switch_failed_apply_rolls_back() {
        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        stager.endpoints.fail = true;
        stager.switch(&step(), at(10)).unwrap_err();
        assert_eq!(
            fx.store.load().unwrap().unwrap().rollback_reason,
            Some(RollbackReason::ApplyFailed)
        );
        assert_one_effective(&fx, PRIOR);
    }

    #[test]
    fn hub_switch_state_file_is_private_and_rejects_corruption() {
        use std::os::unix::fs::PermissionsExt as _;
        let fx = Fixture::new();
        fx.stager().prepare(prepare(), &prior(), at(0)).unwrap();
        let mode = std::fs::metadata(fx.store.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::write(fx.store.path(), b"{").unwrap();
        assert!(fx.store.load().is_err());
        assert!(startup(&fx.store, PRIOR, at(1)).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn hub_switch_watch_waits_while_idle() {
        let fx = Fixture::new();
        let watch = watch(fx.store.clone(), std::time::Duration::from_secs(1));
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(60), watch)
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn hub_switch_watch_survives_an_unreadable_state() {
        let fx = Fixture::new();
        for content in [&b"{"[..], br#"{"version": 2}"#] {
            std::fs::write(fx.store.path(), content).unwrap();
            assert!(startup(&fx.store, PRIOR, at(0)).is_err());
            let watch = watch(fx.store.clone(), std::time::Duration::from_secs(1));
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(60), watch)
                    .await
                    .is_err(),
                "the watch must keep running on an unreadable state"
            );
        }
    }

    #[tokio::test]
    async fn hub_switch_watch_enforces_a_switch_activated_later() {
        let fx = Fixture::new();
        let watch = tokio::spawn(watch(
            fx.store.clone(),
            std::time::Duration::from_millis(50),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let now = Utc::now();
        let late = HubSwitchPrepare {
            deadline: now + Duration::milliseconds(500),
            ..prepare()
        };
        let mut stager = fx.stager();
        stager.prepare(late, &prior(), now).unwrap();
        stager.switch(&step(), now).unwrap();
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), watch)
            .await
            .expect("the watch ends at the deadline")
            .unwrap();
        assert!(ended.unwrap_err().to_string().contains("rolled back"));
        assert_eq!(fx.phase(), Some(HubSwitchPhase::RolledBack));
    }
}
