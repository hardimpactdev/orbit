//! The Orbit Agent's offline staged switch of its hub endpoints (NATS broker and WireGuard hub).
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
//! Confirmation makes the destination permanent: before the confirmed phase is persisted, the destination's URL is
//! written into the agent's bootstrap file (`ORBIT_NATS_URL` in `agent.env`, whole and synced), so every start after a
//! confirmation dials the new broker. A confirmed switch also keeps deciding the URL itself until the next switch.
//! A running daemon reconnects to the switched broker live ([`HubTarget::with_reconnect`]).
//!
//! A rollback puts the prior client endpoints back first and decides on the broker separately: it restarts a local
//! source broker that a broker handoff fenced only while the handoff allows it ([`nats::restart_fenced_source`]),
//! and never once the destination may have accepted writes.
//!
//! A switch that moves the WireGuard tunnel ([`HubTarget`]) renders both interface files at prepare, while the old
//! control channel answers, and persists them with the switch ([`WireGuardPlan`]) before the interface changes. The
//! switch, the startup recovery, the broker-unreachable rollback and the deadline rollback then all apply one of those
//! files locally, with forwarding and the firewall, and need no broker. A rollback never brings back a hub the
//! relocation has fenced.

// Some accessors serve only the tests.
#![cfg_attr(not(test), allow(dead_code))]

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use orbit_agent_vpn::handoff;
use orbit_proto::hub_switch::{
    HubEndpoints, HubSwitchError, HubSwitchPhase, HubSwitchPrepare, HubSwitchState, HubSwitchStep,
    RollbackReason, WireGuardPlan,
};

use crate::executor::roles::nats::{self, SourceRestart};
use crate::executor::{firewall, roles};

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

    /// The destination serves handshakes before the Hub verifies them and installs `vpn`.
    /// Execution and rollback persist their phases before syncing the interface and firewall.
    pub(crate) fn authorizes_hub_listener(&self, interface: &str, port: u16) -> bool {
        let state = match self.load() {
            Ok(Some(state)) => state,
            Ok(None) => return false,
            Err(_) => {
                tracing::warn!("cannot verify the hub switch for the WireGuard firewall");
                return false;
            }
        };
        state.phase == HubSwitchPhase::Switched
            && state.permission(Utc::now()) == orbit_proto::hub_switch::Permission::Valid
            && state
                .prepare
                .wireguard_hub
                .is_some_and(|hub| hub.listen_port == port)
            && state
                .wireguard
                .is_some_and(|plan| plan.interface == interface)
    }

    fn save(&self, state: &HubSwitchState) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec_pretty(state).context("encode the hub switch state")?;
        orbit_atomic_file::publish_file(&self.path, &bytes, STATE_MODE)
            .with_context(|| format!("write {}", self.path.display()))
    }
}

/// Which side of a switch is put in effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Destination,
    Prior,
}

/// Where endpoint settings are applied. Applying sets the endpoints to the given values, so applying the same ones
/// again changes nothing; it must leave every other setting alone.
pub trait Endpoints {
    /// Renders, without changing anything, the local WireGuard plan of a switch that moves the tunnel. Runs at
    /// prepare, while the old control channel answers.
    ///
    /// # Errors
    ///
    /// The node's interface cannot be read or the destination cannot be rendered.
    fn stage(&mut self, prepare: &HubSwitchPrepare) -> anyhow::Result<Option<WireGuardPlan>>;

    /// Puts `side` in effect: `endpoints` and, when the switch moves the tunnel, that side of `wireguard`.
    ///
    /// # Errors
    ///
    /// The endpoints could not be applied.
    fn apply(
        &mut self,
        side: Side,
        endpoints: &HubEndpoints,
        wireguard: Option<&WireGuardPlan>,
    ) -> anyhow::Result<()>;

    /// Makes `endpoints` the node's permanent configuration, durably (written whole and synced), so a start after the
    /// confirmation dials them. Runs before the confirmation is persisted.
    ///
    /// # Errors
    ///
    /// The bootstrap configuration could not be written.
    fn persist(&mut self, endpoints: &HubEndpoints) -> anyhow::Result<()>;

    /// After a rollback restored the client endpoints: restarts a local source broker a handoff fenced, only when
    /// the handoff allows it. Answers the decision.
    ///
    /// # Errors
    ///
    /// The handoff could not be read, or an allowed restart failed.
    fn restart_fenced_source(&mut self) -> anyhow::Result<SourceRestart>;
}

/// The variable of the bootstrap file that names the broker.
pub const NATS_URL_VAR: &str = "ORBIT_NATS_URL";

/// Writes `url` as `ORBIT_NATS_URL` into the bootstrap file at `path` ([`persist_bootstrap_var`]).
///
/// # Errors
///
/// The file could not be read or published.
pub fn persist_bootstrap_nats_url(path: &Path, url: &str) -> anyhow::Result<()> {
    persist_bootstrap_var(path, NATS_URL_VAR, url)
}

/// Sets variable `name` in the `KEY=VALUE` bootstrap file at `path`, keeping every other line and the file's mode. The
/// file is replaced whole and synced with its folder before this returns.
///
/// # Errors
///
/// The file could not be read or published.
pub fn persist_bootstrap_var(path: &Path, name: &str, value: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    // A hub switch and an order that pins the Hub's key may write at once: neither may lose the other's line.
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let (text, mode) = match std::fs::read_to_string(path) {
        Ok(text) => {
            let mode = std::fs::metadata(path)
                .with_context(|| format!("read {}", path.display()))?
                .permissions()
                .mode()
                & 0o777;
            (text, mode)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (String::new(), 0o600),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    let line = format!("{name}={value}");
    let mut out = String::new();
    let mut written = false;
    for existing in text.lines() {
        let names_it = existing
            .trim_start()
            .strip_prefix(name)
            .is_some_and(|rest| rest.trim_start().starts_with('='));
        if !names_it {
            out.push_str(existing);
            out.push('\n');
        } else if !written {
            out.push_str(&line);
            out.push('\n');
            written = true;
        }
    }
    if !written {
        out.push_str(&line);
        out.push('\n');
    }
    orbit_atomic_file::publish_file(path, out.as_bytes(), mode)
        .with_context(|| format!("write {}", path.display()))
}

/// The `ORBIT_NATS_URL` a bootstrap file names, if any.
pub fn bootstrap_nats_url(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()?
        .lines()
        .find_map(|line| {
            let rest = line.trim_start().strip_prefix(NATS_URL_VAR)?.trim_start();
            Some(rest.strip_prefix('=')?.trim().to_owned())
        })
}

/// Projects the firewall after the WireGuard listener changed.
type FirewallSync = Box<dyn Fn() -> Result<(), String> + Send + Sync>;

/// Moves the running daemon's NATS connection to a broker URL, live.
type Reconnect = Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// The node's real endpoints: the NATS URL the daemon connects to, and its WireGuard interface with forwarding and
/// the firewall's listener rule.
pub struct HubTarget {
    /// The broker put in effect last; the daemon connects to it at its next start.
    pub nats_url: Option<String>,
    host: orbit_agent_vpn::Host,
    firewall: FirewallSync,
    /// The bootstrap file (`agent.env`) a confirmation persists the broker into.
    bootstrap: Option<PathBuf>,
    /// The local broker a handoff may have fenced.
    broker: Option<(nats::Paths, nats::Handoff)>,
    reconnect: Option<Reconnect>,
}

impl HubTarget {
    /// Over `host`, syncing the firewall with `firewall` after each interface change.
    pub fn new(
        host: orbit_agent_vpn::Host,
        firewall: impl Fn() -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            nats_url: None,
            host,
            firewall: Box::new(firewall),
            bootstrap: None,
            broker: None,
            reconnect: None,
        }
    }

    /// The node's own interface and firewall, its bootstrap file and its broker.
    pub fn system(roles: &roles::Settings) -> Self {
        let host = orbit_agent_vpn::Host::system(roles.wireguard_interface(), &roles.prefix);
        let bootstrap = PathBuf::from(format!("{}/agent.env", roles.etc()));
        let handoff = nats::Handoff::in_state_dir(&roles.state);
        let roles = roles.clone();
        let mut target = Self::new(host, move || {
            firewall::moving(&roles, &firewall::Sent::Nothing, |listen| listen())
        });
        target.bootstrap = Some(bootstrap);
        target.broker = Some((nats::Paths::default(), handoff));
        target
    }

    /// Moves the running daemon to each broker this target puts in effect, without a restart.
    #[must_use]
    pub fn with_reconnect(
        mut self,
        reconnect: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.reconnect = Some(Box::new(reconnect));
        self
    }

    pub fn host(&self) -> &orbit_agent_vpn::Host {
        &self.host
    }
}

impl Endpoints for HubTarget {
    fn stage(&mut self, prepare: &HubSwitchPrepare) -> anyhow::Result<Option<WireGuardPlan>> {
        if !prepare.moves_wireguard() {
            return Ok(None);
        }
        let prior = handoff::snapshot(&self.host).map_err(anyhow::Error::msg)?;
        let destination = match (&prepare.wireguard_hub, &prepare.destination) {
            (Some(hub), _) => handoff::render_hub(&self.host, hub).map(|(file, _)| file),
            (
                None,
                HubEndpoints {
                    vpn_hub_endpoint: Some(endpoint),
                    vpn_hub_public_key: Some(key),
                    ..
                },
            ) => handoff::render_peer_switch(&self.host, &prior, endpoint, key),
            (None, _) => Err("wireguard.switch_invalid: no hub to switch to".into()),
        }
        .map_err(anyhow::Error::msg)?;
        Ok(Some(WireGuardPlan {
            interface: self.host.interface.clone(),
            prior,
            destination,
        }))
    }

    fn apply(
        &mut self,
        side: Side,
        endpoints: &HubEndpoints,
        wireguard: Option<&WireGuardPlan>,
    ) -> anyhow::Result<()> {
        if let Some(plan) = wireguard {
            anyhow::ensure!(
                plan.interface == self.host.interface,
                "the hub switch was planned for interface {}, not {}",
                plan.interface,
                self.host.interface
            );
            let file = match side {
                Side::Destination => &plan.destination,
                Side::Prior => &plan.prior,
            };
            if side == Side::Prior && handoff::is_hub(file) && handoff::is_fenced(&self.host) {
                // The relocation fenced this hub: a rollback must never bring its listener back.
                tracing::warn!(
                    interface = %plan.interface,
                    "the former hub is fenced; the rollback leaves its WireGuard interface down"
                );
            } else {
                handoff::apply_switch(&self.host, file)
                    .map_err(anyhow::Error::msg)
                    .context("apply the WireGuard interface")?;
                (self.firewall)()
                    .map_err(anyhow::Error::msg)
                    .context("sync the firewall with the WireGuard listener")?;
            }
        }
        let moved = self.nats_url.as_deref() != Some(endpoints.nats_url.as_str());
        self.nats_url = Some(endpoints.nats_url.clone());
        if moved && let Some(reconnect) = &self.reconnect {
            // The daemon's next start dials it anyway; a failed live move is not a failed switch.
            if let Err(err) = reconnect(&endpoints.nats_url) {
                tracing::warn!(%err, nats = %endpoints.nats_url, "reconnect to the switched NATS broker");
            }
        }
        Ok(())
    }

    fn persist(&mut self, endpoints: &HubEndpoints) -> anyhow::Result<()> {
        match &self.bootstrap {
            Some(path) => persist_bootstrap_nats_url(path, &endpoints.nats_url),
            None => Ok(()),
        }
    }

    fn restart_fenced_source(&mut self) -> anyhow::Result<SourceRestart> {
        match &self.broker {
            Some((paths, handoff)) => nats::restart_fenced_source(paths, handoff, &nats::System)
                .map_err(anyhow::Error::msg),
            None => Ok(SourceRestart::NotFenced),
        }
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
        // The whole local plan, rendered while the old control channel answers, is persisted in one write before
        // any endpoint or interface changes.
        let wireguard = self
            .endpoints
            .stage(&prepare)
            .context("stage the WireGuard switch")?;
        anyhow::ensure!(
            wireguard.is_some() == prepare.moves_wireguard(),
            "the hub switch's WireGuard plan does not match its prepare"
        );
        let mut state = HubSwitchState::new(prepare, current.clone(), now);
        state.wireguard = wireguard;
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
        if let Err(err) = apply(&mut self.endpoints, &state, Side::Destination) {
            tracing::warn!(
                err = format!("{err:#}"),
                "apply the hub switch destination; rolling back"
            );
            self.roll_back(state, RollbackReason::ApplyFailed)?;
            return Err(err.context("apply the hub switch destination"));
        }
        Ok(Outcome::of(&state, false))
    }

    /// Takes the switch prepared for `operation`, when one is persisted and not yet taken: a broker handoff's fenced
    /// source follows the moved broker on its own, since no order reaches it once its broker stopped. Answers the
    /// outcome, or `None` when no switch of that Operation is prepared here.
    ///
    /// # Errors
    ///
    /// As [`Self::switch`].
    pub fn switch_prepared(
        &mut self,
        operation: uuid::Uuid,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<Outcome>> {
        match self.store.load()? {
            Some(state)
                if state.prepare.operation_id == operation
                    && state.phase == HubSwitchPhase::Prepared =>
            {
                self.switch(&state.step(), now).map(Some)
            }
            _ => Ok(None),
        }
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
        // The destination becomes permanent on disk first: a start after the confirmation must never dial the prior
        // broker, which a relocation retires.
        self.endpoints
            .persist(&state.prepare.destination)
            .context("persist the confirmed NATS broker")?;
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
            && let Err(err) = apply(&mut self.endpoints, &state, Side::Destination)
        {
            tracing::warn!(
                err = format!("{err:#}"),
                "apply the hub switch destination again; rolling back"
            );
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
            apply(&mut self.endpoints, &state, Side::Prior)
                .context("apply the prior hub endpoints")?;
        }
        // The client endpoints are back; whether the prior broker may run again is a separate decision that only the
        // handoff's markers make.
        match self
            .endpoints
            .restart_fenced_source()
            .context("decide on the fenced source broker")?
        {
            SourceRestart::NotFenced => {}
            SourceRestart::Allowed => tracing::warn!(
                operation = %state.prepare.operation_id,
                "the rollback restarted the fenced source broker before its store left"
            ),
            SourceRestart::Forbidden(why) => tracing::error!(
                operation = %state.prepare.operation_id,
                why,
                "the rollback leaves the fenced source broker stopped"
            ),
        }
        Ok(Outcome::of(&state, false))
    }
}

/// Puts one side of `state` in effect.
fn apply<E: Endpoints>(
    endpoints: &mut E,
    state: &HubSwitchState,
    side: Side,
) -> anyhow::Result<()> {
    let target = match side {
        Side::Destination => &state.prepare.destination,
        Side::Prior => &state.prior,
    };
    endpoints.apply(side, target, state.wireguard.as_ref())
}

fn rolled_back(state: &HubSwitchState) -> HubSwitchError {
    HubSwitchError::RolledBack(state.rollback_reason.unwrap_or(RollbackReason::Requested))
}

/// The NATS URL to connect to: an active or confirmed switch's effective broker, otherwise `bootstrap`
/// (`ORBIT_NATS_URL`). A confirmed switch never falls back to a bootstrap URL that may still name the retired broker.
pub fn effective_nats_url<'a>(bootstrap: &'a str, state: Option<&'a HubSwitchState>) -> &'a str {
    match state.filter(|state| state.is_active() || state.phase == HubSwitchPhase::Confirmed) {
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

/// Settles the persisted switch in `store` at `now` over `target` and picks the NATS URL, with `bootstrap` as
/// `ORBIT_NATS_URL`.
///
/// # Errors
///
/// The state file is unreadable or inconsistent, or persisting or applying failed.
pub fn startup<E: Endpoints>(
    store: &Store,
    target: E,
    bootstrap: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Startup> {
    let mut stager = Stager::new(store.clone(), target);
    let state = stager.recover(now)?;
    let nats_url = effective_nats_url(bootstrap, state.as_ref()).to_owned();
    if let Some(confirmed) = state
        .as_ref()
        .filter(|s| s.phase == HubSwitchPhase::Confirmed && bootstrap != nats_url)
    {
        // A bootstrap file that lost the confirmed broker (restored or edited) gets it back.
        stager
            .endpoints
            .persist(&confirmed.prepare.destination)
            .context("persist the confirmed NATS broker again")?;
    }
    Ok(Startup {
        nats_url,
        active: state.filter(HubSwitchState::is_active),
    })
}

/// Checks the persisted switch every `period`, and an active one also at its deadline, so a switch that becomes
/// active while the daemon runs is enforced too. Ends with an error only when a switch rolled back, so the daemon
/// restarts on the prior endpoints. An unreadable or inconsistent state file is logged and checked again on the next
/// period, as at start: it never ends the watch, which would take the node off the order channel.
pub async fn watch<E: Endpoints>(
    store: Store,
    target: E,
    period: std::time::Duration,
) -> anyhow::Result<()> {
    let mut stager = Stager::new(store, target);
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
            wireguard_hub: None,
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
        /// The bootstrap file a confirmation persists into: `agent.env` beside the settings.
        bootstrap: PathBuf,
        fail_persist: bool,
        /// A local source broker a handoff fenced, when the node is one.
        fenced: Option<(
            nats::Paths,
            nats::Handoff,
            std::sync::Arc<nats::tests::FakeService>,
        )>,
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
                bootstrap: path.with_file_name("agent.env"),
                path,
                writes: 0,
                fail: false,
                fail_persist: false,
                fenced: None,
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
        fn stage(&mut self, prepare: &HubSwitchPrepare) -> anyhow::Result<Option<WireGuardPlan>> {
            use orbit_proto::hub_switch::WireGuardConfig;
            let file = |config: Option<String>| WireGuardConfig {
                config,
                forwarding: false,
            };
            Ok(prepare.moves_wireguard().then(|| WireGuardPlan {
                interface: "orbit".into(),
                prior: file(self.settings().get("wireguard").cloned()),
                destination: file(Some("destination tunnel".into())),
            }))
        }

        fn apply(
            &mut self,
            side: Side,
            target: &HubEndpoints,
            wireguard: Option<&WireGuardPlan>,
        ) -> anyhow::Result<()> {
            anyhow::ensure!(!self.fail, "synthetic apply failure");
            let tunnel = wireguard.and_then(|plan| match side {
                Side::Destination => plan.destination.config.clone(),
                Side::Prior => plan.prior.config.clone(),
            });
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
                put("wireguard", tunnel.as_ref()),
            ]
            .contains(&true);
            if changed {
                self.writes += 1;
                std::fs::write(&self.path, serde_json::to_vec(&settings).unwrap())?;
            }
            Ok(())
        }

        fn persist(&mut self, endpoints: &HubEndpoints) -> anyhow::Result<()> {
            anyhow::ensure!(!self.fail_persist, "synthetic persist failure");
            persist_bootstrap_nats_url(&self.bootstrap, &endpoints.nats_url)
        }

        fn restart_fenced_source(&mut self) -> anyhow::Result<SourceRestart> {
            match &self.fenced {
                Some((paths, handoff, service)) => {
                    nats::restart_fenced_source(paths, handoff, service.as_ref())
                        .map_err(anyhow::Error::msg)
                }
                None => Ok(SourceRestart::NotFenced),
            }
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

        fn synthetic(&self) -> Synthetic {
            Synthetic::open(self.settings.clone())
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
    fn a_fenced_source_takes_only_the_switch_prepared_for_its_operation() {
        let fx = Fixture::new();
        let mut stager = fx.stager();
        assert!(
            stager
                .switch_prepared(prepare().operation_id, at(0))
                .unwrap()
                .is_none()
        );
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        assert!(
            stager
                .switch_prepared(uuid::Uuid::from_u128(77), at(5))
                .unwrap()
                .is_none(),
            "another Operation's switch stays prepared"
        );
        assert_eq!(fx.phase(), Some(HubSwitchPhase::Prepared));
        let switched = stager
            .switch_prepared(prepare().operation_id, at(10))
            .unwrap()
            .expect("the prepared switch");
        assert_eq!(switched.effective, prepare().destination);
        assert_one_effective(&fx, DEST);
        // Taken once: a replay changes nothing.
        assert!(
            stager
                .switch_prepared(prepare().operation_id, at(11))
                .unwrap()
                .is_none()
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
        let start = startup(&fx.store, fx.synthetic(), PRIOR, at(0)).unwrap();
        assert_eq!(
            (start.nats_url.as_str(), start.active.is_none()),
            (PRIOR, true)
        );
        assert!(!fx.store.path().exists());

        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        let start = startup(&fx.store, fx.synthetic(), PRIOR, at(5)).unwrap();
        assert_eq!(start.nats_url, PRIOR, "a prepared switch has not moved yet");
        stager.switch(&step(), at(10)).unwrap();
        // An active switch wins over the bootstrap URL at every restart while it is authorized.
        for now in [20, 100, 299] {
            let start = startup(&fx.store, fx.synthetic(), PRIOR, at(now)).unwrap();
            assert_eq!(start.nats_url, DEST);
            assert!(start.active.is_some());
        }
        // Past the deadline, a restart rolls back and ORBIT_NATS_URL decides again.
        let start = startup(&fx.store, fx.synthetic(), PRIOR, at(300)).unwrap();
        assert_eq!(
            (start.nats_url.as_str(), start.active.is_none()),
            (PRIOR, true)
        );
        assert_eq!(fx.phase(), Some(HubSwitchPhase::RolledBack));
        let start = startup(&fx.store, fx.synthetic(), PRIOR, at(10_000)).unwrap();
        assert_eq!(start.nats_url, PRIOR);

        // After confirmation the switch is no longer active: the bootstrap URL, rewritten by the playbook, decides.
        let fx = Fixture::new();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        stager.switch(&step(), at(10)).unwrap();
        stager.confirm(&step(), at(20)).unwrap();
        let start = startup(&fx.store, fx.synthetic(), DEST, at(30)).unwrap();
        assert_eq!(
            (start.nats_url.as_str(), start.active.is_none()),
            (DEST, true)
        );
    }

    #[test]
    fn confirmed_switch_survives_restart() {
        use std::os::unix::fs::PermissionsExt as _;
        let fx = Fixture::new();
        let env = fx.settings.with_file_name("agent.env");
        let before =
            format!("ORBIT_NODE=beast\n{NATS_URL_VAR}={PRIOR}\nORBIT_SUBJECT_PREFIX=orbit\n");
        std::fs::write(&env, &before).unwrap();
        std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o640)).unwrap();
        let mut stager = fx.stager();
        stager.prepare(prepare(), &prior(), at(0)).unwrap();
        stager.switch(&step(), at(10)).unwrap();

        // The confirmation is recorded only after the broker is durable in the bootstrap file.
        stager.endpoints.fail_persist = true;
        stager.confirm(&step(), at(20)).unwrap_err();
        assert_eq!(fx.phase(), Some(HubSwitchPhase::Switched));
        assert_eq!(std::fs::read_to_string(&env).unwrap(), before);
        stager.endpoints.fail_persist = false;
        stager.confirm(&step(), at(21)).unwrap();
        assert_eq!(fx.phase(), Some(HubSwitchPhase::Confirmed));
        assert_eq!(
            std::fs::read_to_string(&env).unwrap(),
            format!("ORBIT_NODE=beast\n{NATS_URL_VAR}={DEST}\nORBIT_SUBJECT_PREFIX=orbit\n"),
            "only the broker line changed"
        );
        assert_eq!(
            std::fs::metadata(&env).unwrap().permissions().mode() & 0o777,
            0o640
        );
        drop(stager);

        // Restarts long after the deadline read the bootstrap file and dial the new broker; nothing rolls back.
        for now in [30, 300, 10_000] {
            let bootstrap = bootstrap_nats_url(&env).unwrap();
            let start = startup(&fx.store, fx.synthetic(), &bootstrap, at(now)).unwrap();
            assert_eq!(start.nats_url, DEST);
            assert!(start.active.is_none());
        }
        assert_eq!(fx.phase(), Some(HubSwitchPhase::Confirmed));
        assert_one_effective(&fx, DEST);

        // A bootstrap file put back to the old broker never takes the node back to it, and is repaired.
        std::fs::write(&env, &before).unwrap();
        let start = startup(&fx.store, fx.synthetic(), PRIOR, at(20_000)).unwrap();
        assert_eq!(start.nats_url, DEST);
        assert_eq!(bootstrap_nats_url(&env).as_deref(), Some(DEST));
    }

    #[test]
    fn expired_deadline_never_restarts_a_fenced_source() {
        use nats::tests::fenced_source;
        use nats::{SourceExport, marker};

        // The node is the source broker: its clients switch to the destination, then the relocation fences it.
        let node = |accepted_by: &str| {
            let fx = Fixture::new();
            let broker = tempfile::tempdir().unwrap();
            let (paths, handoff, service) = fenced_source(broker.path());
            let service = std::sync::Arc::new(service);
            match accepted_by {
                // The source began sending its archive.
                "served" => crate::executor::roles::nats_transfer::Exported::serving(
                    &SourceExport::new(handoff.clone()),
                )
                .unwrap(),
                // The destination reported that it accepts writes.
                "accepted" => handoff.mark(marker::ACCEPTED, nats::tests::OP).unwrap(),
                _ => {}
            }
            let fenced = Some((paths.clone(), handoff, std::sync::Arc::clone(&service)));
            let stager = move |fx: &Fixture| {
                let mut endpoints = Synthetic::open(fx.settings.clone());
                endpoints.fenced = fenced.clone();
                Stager::new(fx.store.clone(), endpoints)
            };
            let mut s = stager(&fx);
            s.prepare(prepare(), &prior(), at(0)).unwrap();
            s.switch(&step(), at(10)).unwrap();
            (fx, broker, paths, service, stager)
        };
        let started = |service: &nats::tests::FakeService| {
            service
                .calls()
                .iter()
                .filter(|c| *c == "start" || *c == "unmask")
                .count()
        };

        for accepted_by in ["served", "accepted"] {
            let (fx, _broker, paths, service, stager) = node(accepted_by);
            // No confirmation arrives: the deadline rolls the client endpoints back...
            let rolled = stager(&fx).enforce(at(300)).unwrap().unwrap();
            assert_eq!(rolled.phase, HubSwitchPhase::RolledBack);
            assert_eq!(
                fx.store.load().unwrap().unwrap().rollback_reason,
                Some(RollbackReason::DeadlineExpired)
            );
            assert_one_effective(&fx, PRIOR);
            // ...but never starts the fenced source once the destination may accept writes.
            assert_eq!(started(&service), 0, "{accepted_by}: {:?}", service.calls());
            assert!(nats::masked(&paths), "{accepted_by}");
            // Nor does a restart, a replayed rollback, or a late one.
            startup(
                &fx.store,
                {
                    let mut e = Synthetic::open(fx.settings.clone());
                    e.fenced = stager(&fx).endpoints.fenced.clone();
                    e
                },
                PRIOR,
                at(400),
            )
            .unwrap();
            assert!(
                stager(&fx)
                    .rollback(&step(), RollbackReason::Requested)
                    .unwrap()
                    .replay
            );
            assert_eq!(started(&service), 0, "{accepted_by}");
            assert!(nats::masked(&paths));
        }

        // Before any byte of the store left, the same rollback may bring the source back, after the clients.
        let (fx, _broker, paths, service, stager) = node("none");
        stager(&fx).enforce(at(300)).unwrap().unwrap();
        assert_one_effective(&fx, PRIOR);
        assert_eq!(started(&service), 2);
        assert!(!nats::masked(&paths));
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
        assert_eq!(
            startup(&fx.store, fx.synthetic(), PRIOR, at(20))
                .unwrap()
                .nats_url,
            PRIOR
        );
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
        assert!(startup(&fx.store, fx.synthetic(), PRIOR, at(1)).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn hub_switch_watch_waits_while_idle() {
        let fx = Fixture::new();
        let watch = watch(
            fx.store.clone(),
            fx.synthetic(),
            std::time::Duration::from_secs(1),
        );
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
            assert!(startup(&fx.store, fx.synthetic(), PRIOR, at(0)).is_err());
            let watch = watch(
                fx.store.clone(),
                fx.synthetic(),
                std::time::Duration::from_secs(1),
            );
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
            fx.synthetic(),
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

    /// The real target over the WireGuard sandbox (in-memory kernel, stub tools) and the netlink firewall over an
    /// in-memory table that reads the sandbox's interface file for its listener rule.
    mod wireguard {
        use std::sync::{Arc, Mutex};

        use orbit_agent_vpn::fixture::{Fixture, other_public, public};
        use orbit_firewall::nft::Expr;
        use orbit_proto::firewall::PolicyMode;
        use orbit_proto::hub_switch::{WireGuardHubPeer, WireGuardHubPlan};
        use serde_json::json;

        use super::*;
        use crate::executor::firewall::tests::TestKernel;

        const OLD_HUB: &str = "HHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHA=";
        const NEW_HUB_ENDPOINT: &str = "203.0.113.9:51820";

        struct Node {
            vpn: Fixture,
            _dir: tempfile::TempDir,
            store: Store,
            roles: roles::Settings,
            firewall: Arc<Mutex<TestKernel>>,
            syncs: Arc<Mutex<usize>>,
        }

        impl Node {
            fn new() -> Self {
                let vpn = Fixture::new("orbit");
                let dir = tempfile::tempdir().unwrap();
                let mut roles = roles::tests::settings("orbit");
                roles.state = dir.path().to_str().unwrap().into();
                let firewall = TestKernel::with_wireguard_config(vpn.host.config());
                firewall
                    .restore(&roles, || Ok(PolicyMode::Enforce))
                    .unwrap();
                Self {
                    store: Store::in_state_dir(dir.path()),
                    vpn,
                    _dir: dir,
                    roles,
                    firewall: Arc::new(Mutex::new(firewall)),
                    syncs: Arc::default(),
                }
            }

            /// A node on the old hub, as `node.wireguard_converge` left it.
            fn peer() -> Self {
                Self::peer_with_listener(None)
            }

            fn peer_with_listener(listen_port: Option<u16>) -> Self {
                let node = Self::new();
                let params = json!({
                    "address": "10.6.0.5/24",
                    "listen_port": listen_port,
                    "hub": {"public_key": OLD_HUB, "endpoint": "198.51.100.1:51820", "allowed_ips": "10.6.0.0/24"},
                    "dns": null,
                });
                let input = orbit_agent_vpn::parse_peer(&params).unwrap();
                orbit_agent_vpn::converge_peer(&node.vpn.host, &input, &params).unwrap();
                node
            }

            /// The old hub, as `vpn.converge` left it.
            fn hub() -> Self {
                let node = Self::new();
                TestKernel::install_vpn(&node.roles);
                let input = orbit_agent_vpn::HubInput::parse(&json!({
                    "address": "10.6.0.1/24", "listen_port": 51820,
                    "peers": [{"name": "beast", "public_key": "EEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEA=", "address": "10.6.0.5"}],
                    "dns": {}, "transport_ports": {"nats": 4222, "agent_nats": 4223, "wireguard": 51820},
                }))
                .unwrap();
                orbit_agent_vpn::converge_hub(&node.vpn.host, &input, |_| Ok(())).unwrap();
                node.firewall
                    .lock()
                    .unwrap()
                    .moving(&node.roles, &firewall::Sent::Nothing, |listen| listen())
                    .unwrap();
                node
            }

            /// The target a fresh process builds, as at each of the daemon's three call sites.
            fn target(&self) -> HubTarget {
                let (roles, kernel, syncs) = (
                    self.roles.clone(),
                    self.firewall.clone(),
                    self.syncs.clone(),
                );
                HubTarget::new(self.vpn.host.clone(), move || {
                    *syncs.lock().unwrap() += 1;
                    kernel
                        .lock()
                        .unwrap()
                        .moving(&roles, &firewall::Sent::Nothing, |listen| listen())
                })
            }

            fn stager(&self) -> Stager<HubTarget> {
                Stager::new(self.store.clone(), self.target())
            }

            fn syncs(&self) -> usize {
                *self.syncs.lock().unwrap()
            }

            fn config(&self) -> String {
                std::fs::read_to_string(self.vpn.host.config()).unwrap()
            }

            fn hub_keys(&self) -> Vec<String> {
                self.vpn
                    .live_peers()
                    .into_iter()
                    .map(|(key, _)| key)
                    .collect()
            }

            /// Whether the firewall lets peers reach each other through this node.
            fn forwards_peers(&self) -> bool {
                let table = self.firewall.lock().unwrap().ruleset();
                table
                    .rules
                    .iter()
                    .any(|rule| rule.comment == "floor:wireguard-forward")
            }

            /// Whether the firewall accepts the WireGuard listener on `port`.
            fn listener_open(&self, port: u16) -> bool {
                self.firewall.lock().unwrap().ruleset().rules.iter().any(|rule| {
                    rule.chain == "input"
                        && rule.comment == "floor:wireguard"
                        && rule.exprs.iter().any(
                            |expr| matches!(expr, Expr::Cmp { data, .. } if data == &port.to_be_bytes()),
                        )
                })
            }
        }

        /// A VPN-only relocation: the broker stays, the tunnel moves to the new hub.
        fn peer_move() -> HubSwitchPrepare {
            HubSwitchPrepare {
                destination: HubEndpoints {
                    nats_url: PRIOR.into(),
                    vpn_hub_endpoint: Some(NEW_HUB_ENDPOINT.into()),
                    vpn_hub_public_key: Some(other_public()),
                },
                ..prepare()
            }
        }

        #[test]
        fn hub_switch_real_target_moves_the_tunnel_and_keeps_the_broker() {
            let node = Node::peer();
            let before = node.config();
            let mut stager = node.stager();
            stager.prepare(peer_move(), &prior(), at(0)).unwrap();
            // The whole plan is persisted; the interface has not moved.
            let state = node.store.load().unwrap().unwrap();
            let plan = state.wireguard.as_ref().unwrap();
            assert_eq!(plan.prior.config.as_deref(), Some(before.as_str()));
            assert!(
                plan.destination
                    .config
                    .as_deref()
                    .unwrap()
                    .contains(&format!("Endpoint = {NEW_HUB_ENDPOINT}\n"))
            );
            assert_eq!(node.hub_keys(), vec![OLD_HUB.to_owned()]);
            assert_eq!(node.syncs(), 0);

            stager.switch(&step(), at(10)).unwrap();
            assert_eq!(node.hub_keys(), vec![other_public()]);
            assert_eq!(node.vpn.kernel.addresses_of("orbit"), vec!["10.6.0.5/24"]);
            assert_eq!(node.syncs(), 1, "the firewall follows the interface");
            assert_eq!(stager.endpoints().nats_url.as_deref(), Some(PRIOR));
            stager.confirm(&step(), at(20)).unwrap();
            assert_eq!(stager.enforce(at(1000)).unwrap(), None);
            assert_eq!(node.hub_keys(), vec![other_public()]);
            let start = startup(&node.store, node.target(), PRIOR, at(1001)).unwrap();
            assert_eq!(start.nats_url, PRIOR, "the broker never moved");
        }

        #[test]
        fn hub_switch_real_target_rolls_back_offline_from_its_own_file() {
            let node = Node::peer();
            let before = node.config();
            node.stager().prepare(peer_move(), &prior(), at(0)).unwrap();
            node.stager().switch(&step(), at(10)).unwrap();
            // From here on nothing resolves and no broker answers: the rollback runs from the persisted plan alone.
            let offline = orbit_agent_vpn::Host {
                resolver: Arc::new(|endpoint: &str| {
                    endpoint
                        .parse::<std::net::SocketAddr>()
                        .map(|addr| vec![addr])
                        .map_err(|_| std::io::Error::other("no DNS"))
                }),
                ..node.vpn.host.clone()
            };
            let (roles, firewall) = (node.roles.clone(), node.firewall.clone());
            let target = HubTarget::new(offline, move || {
                firewall
                    .lock()
                    .unwrap()
                    .moving(&roles, &firewall::Sent::Nothing, |listen| listen())
            });
            let rolled = Stager::new(node.store.clone(), target)
                .broker_unreachable()
                .unwrap()
                .unwrap();
            assert_eq!(rolled.phase, HubSwitchPhase::RolledBack);
            assert_eq!(node.hub_keys(), vec![OLD_HUB.to_owned()]);
            assert_eq!(node.config(), before, "the prior file, byte for byte");

            // The deadline path rolls back the same way.
            let node = Node::peer();
            node.stager().prepare(peer_move(), &prior(), at(0)).unwrap();
            node.stager().switch(&step(), at(10)).unwrap();
            assert!(node.stager().enforce(at(300)).unwrap().is_some());
            assert_eq!(node.hub_keys(), vec![OLD_HUB.to_owned()]);
            assert_eq!(node.syncs(), 2);
        }

        #[test]
        fn hub_switch_real_target_crash_before_interface_mutation() {
            let node = Node::peer();
            let before = node.config();
            node.stager().prepare(peer_move(), &prior(), at(0)).unwrap();
            // A crash right after the prepare: a restart touches nothing.
            let start = startup(&node.store, node.target(), PRIOR, at(5)).unwrap();
            assert!(start.active.is_some());
            assert_eq!(node.config(), before);
            assert_eq!(node.hub_keys(), vec![OLD_HUB.to_owned()]);
            assert_eq!(node.syncs(), 0);

            // A crash after the switch was persisted, before the interface changed: recovery applies it.
            let mut state = node.store.load().unwrap().unwrap();
            state.phase = HubSwitchPhase::Switched;
            node.store.save(&state).unwrap();
            assert_eq!(node.hub_keys(), vec![OLD_HUB.to_owned()]);
            startup(&node.store, node.target(), PRIOR, at(20)).unwrap();
            assert_eq!(node.hub_keys(), vec![other_public()]);
            // Past the deadline, the next start rolls the tunnel back.
            let start = startup(&node.store, node.target(), PRIOR, at(300)).unwrap();
            assert!(start.active.is_none());
            assert_eq!(node.config(), before);
        }

        #[test]
        fn hub_switch_real_target_failed_apply_restores_the_prior_tunnel() {
            let node = Node::peer();
            node.stager().prepare(peer_move(), &prior(), at(0)).unwrap();
            node.vpn.kernel.fail("configure");
            assert!(node.stager().switch(&step(), at(10)).is_err());
            node.vpn.kernel.unfail("configure");
            assert_eq!(
                node.store.load().unwrap().unwrap().rollback_reason,
                Some(RollbackReason::ApplyFailed)
            );
            assert_eq!(node.hub_keys(), vec![OLD_HUB.to_owned()]);
        }

        #[test]
        fn hub_switch_real_target_stages_the_destination_hub_passively_and_syncs_the_firewall() {
            // The member already listens on the planned port for LAN peers. It has no vpn mark.
            let node = Node::peer_with_listener(Some(51821));
            let now = Utc::now();
            let staged = HubSwitchPrepare {
                deadline: now + Duration::seconds(300),
                destination: HubEndpoints::nats(PRIOR),
                wireguard_hub: Some(WireGuardHubPlan {
                    address: "10.6.0.5/24".into(),
                    listen_port: 51821,
                    peers: vec![WireGuardHubPeer {
                        name: "sabre".into(),
                        public_key: "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFA=".into(),
                        address: "10.6.0.6".parse().unwrap(),
                    }],
                }),
                ..prepare()
            };
            let mut stager = node.stager();
            stager.prepare(staged, &prior(), now).unwrap();
            assert_eq!(node.syncs(), 0);
            let mut ports =
                orbit_proto::firewall::TransportPorts::bootstrap(node.roles.agent_nats_port);
            ports.wireguard = std::num::NonZeroU16::new(51820);
            node.firewall
                .lock()
                .unwrap()
                .configure(&node.roles, Some(ports))
                .unwrap();
            assert_eq!(
                node.hub_keys(),
                vec![OLD_HUB.to_owned()],
                "staging is passive"
            );
            assert!(!node.listener_open(51821) && !node.forwards_peers());
            assert_eq!(
                orbit_agent_vpn::handoff::public_key(&node.vpn.host).unwrap(),
                public()
            );

            stager.switch(&step(), now).unwrap();
            assert_eq!(node.vpn.kernel.listen_port("orbit"), Some(51821));
            assert!(
                node.listener_open(51821),
                "the firewall opens the new listener"
            );
            assert!(node.forwards_peers(), "and its peers reach each other");
            assert!(
                !node.listener_open(51820),
                "only the planned listener is authorized"
            );
            stager.rollback(&step(), RollbackReason::Requested).unwrap();
            assert_eq!(node.vpn.kernel.listen_port("orbit"), Some(51821));
            assert_eq!(node.hub_keys(), vec![OLD_HUB.to_owned()]);
            assert!(!node.listener_open(51821), "and closes it on rollback");
            assert!(!node.forwards_peers());
        }

        #[test]
        fn hub_switch_fenced_former_hub_never_reactivates_on_an_expired_deadline() {
            let node = Node::hub();
            let hub_file = node.config();
            assert!(node.listener_open(51820));
            let mut stager = node.stager();
            // The former hub becomes a peer of the new hub, then the relocation fences it before confirming.
            stager.prepare(peer_move(), &prior(), at(0)).unwrap();
            stager.switch(&step(), at(10)).unwrap();
            assert_eq!(node.hub_keys(), vec![other_public()]);
            assert!(!node.listener_open(51820));
            orbit_agent_vpn::fence_hub(&node.vpn.host).unwrap();

            // No confirmation arrives: the deadline rolls the switch back, but never to the fenced hub.
            let rolled = node.stager().enforce(at(300)).unwrap().unwrap();
            assert_eq!(rolled.phase, HubSwitchPhase::RolledBack);
            assert_ne!(node.config(), hub_file);
            assert_eq!(node.hub_keys(), vec![other_public()]);
            assert!(!node.listener_open(51820));
            // Nor does a restart, a replayed rollback or boot.
            startup(&node.store, node.target(), PRIOR, at(400)).unwrap();
            assert!(
                node.stager()
                    .rollback(&step(), RollbackReason::Requested)
                    .unwrap()
                    .replay
            );
            assert!(
                orbit_agent_vpn::wireguard_up(&node.vpn.host).is_ok(),
                "the peer file comes up"
            );
            assert_eq!(node.hub_keys(), vec![other_public()]);
            assert!(!node.config().contains("ListenPort"));
            assert!(!node.listener_open(51820));
        }
    }
}
