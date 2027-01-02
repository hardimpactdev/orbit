//! The Hub's orders of a staged hub switch (`hub_switch.*`), of the former hub's fence and retirement
//! (`vpn.hub_fence`, `vpn.hub_retire`) and of a broker handoff (`broker.*`). Each is bound to an Operation and step;
//! the switch itself is [`crate::hub_switch`], which keeps working without these orders once prepared.
//!
//! The orders of a switch mean the same over NATS and over the message bus. The connection that brings one decides
//! nothing, and a switch moves no connection but the one to the broker, when it changes the broker ([`Broker`]).
//!
//! The broker orders are thin: they read their typed params and call the Context- and NATS-free host primitives in
//! [`roles::nats`]. Since no order arrives after the source is fenced, the stage starts what runs afterwards on its
//! own: the source's HTTPS listener and the destination's pull, import and activation. A restarted agent resumes them
//! ([`resume_broker_handoff`]) before it dials any broker.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_proto::hub_switch::{
    BrokerHandoffSide, BrokerHandoffStage, BrokerHandoffStep, BrokerPassiveInstall, HubEndpoints,
    HubRetirement, HubSwitchError, HubSwitchPrepare, HubSwitchStep, RollbackReason,
};
use orbit_proto::{ActionError, action};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::roles::nats;
use super::{Context, firewall, role, roles};
use crate::hub_switch::{self, HubTarget, Outcome, Side, Stager, Startup, Store};

fn input<T: DeserializeOwned>(params: &Value) -> Result<T, ActionError> {
    T::deserialize(params).map_err(|err| ActionError::coded("hub_switch.input_invalid", err))
}

/// A refusal keeps its typed reason as the code; anything else failed applying or persisting.
fn failure(err: &anyhow::Error) -> ActionError {
    let code = match err.downcast_ref::<HubSwitchError>() {
        Some(HubSwitchError::NotPrepared) => "hub_switch.not_prepared",
        Some(HubSwitchError::OperationMismatch | HubSwitchError::StepMismatch) => {
            "hub_switch.step_mismatch"
        }
        Some(HubSwitchError::ConflictingReplay) => "hub_switch.conflicting_replay",
        Some(HubSwitchError::NotSwitched) => "hub_switch.not_switched",
        Some(HubSwitchError::RolledBack(_)) => "hub_switch.rolled_back",
        Some(HubSwitchError::AlreadyConfirmed) => "hub_switch.already_confirmed",
        Some(HubSwitchError::DeadlinePassed | HubSwitchError::DeadlineTooFar) => {
            "hub_switch.deadline_invalid"
        }
        Some(_) => "hub_switch.input_invalid",
        None => "hub_switch.failed",
    };
    ActionError::coded(code, format!("{err:#}"))
}

/// How long a rollback tries to bring the broker connection back before the agent starts again.
const MOVE_BACK_WAIT: Duration = Duration::from_secs(5);

/// The broker in effect while this agent runs, and the agent's connection there. It is the one place that says so:
/// whatever dials or names the broker asks here each time, and neither keeps a URL nor works one out from the saved
/// switch, which does not know what the agent started with. Clones share it.
///
/// It begins with `ORBIT_NATS_URL`, before anything can ask. The start settles the saved switch ([`start`]), and from then
/// on each side of a switch that a [`HubTarget`] applies puts its broker in effect. [`Self::follow`] moves the connection
/// there afterwards. An agent that reaches its Hub over the message bus has such a connection only until nothing of its is left in
/// JetStream ([`Self::left`]).
#[derive(Clone)]
pub struct Broker(Arc<Line>);

struct Line {
    effect: watch::Sender<(Side, String)>,
    connection: watch::Sender<Option<Arc<Connection>>>,
}

struct Connection {
    client: async_nats::Client,
    /// The broker the client was sent to last. None while a move has not ended.
    dialed: tokio::sync::Mutex<Option<String>>,
    /// A rollback found that the client cannot go back.
    stranded: CancellationToken,
}

impl Broker {
    /// The broker at `url`, with no connection yet.
    #[must_use]
    pub fn new(url: &str) -> Self {
        Self(Arc::new(Line {
            effect: watch::Sender::new((Side::Destination, url.to_owned())),
            connection: watch::Sender::new(None),
        }))
    }

    /// Takes the agent's `client`, which dialed `url`. An agent has one at a time.
    pub fn connected(&self, client: async_nats::Client, url: &str) {
        self.0.connection.send_replace(Some(Arc::new(Connection {
            client,
            dialed: tokio::sync::Mutex::new(Some(url.to_owned())),
            stranded: CancellationToken::new(),
        })));
    }

    /// Lets go of the agent's client, which closes. What the broker is stays known.
    pub fn left(&self) {
        self.0.connection.send_replace(None);
    }

    /// How the agent's client stands; none for an agent without one.
    pub(crate) fn state(&self) -> Option<async_nats::connection::State> {
        let connection = self.0.connection.borrow();
        connection
            .as_ref()
            .map(|connection| connection.client.connection_state())
    }

    /// Puts the broker of `side` in effect.
    pub(crate) fn put(&self, side: Side, url: &str) {
        self.0.effect.send_replace((side, url.to_owned()));
    }

    /// The broker in effect.
    #[must_use]
    pub fn url(&self) -> String {
        self.0.effect.borrow().1.clone()
    }

    /// Moves the connection to the broker in effect. One that is there already stays as it is, so a switch that keeps the
    /// broker, or a step that comes again, reconnects nothing.
    ///
    /// The NATS client takes another broker only while it is connected. Without a connection a move to the destination
    /// waits for one. A rollback does not: the prior broker is there, so the agent starts again to dial it
    /// ([`Self::stranded`]), as after a rollback at the deadline.
    pub async fn follow(self) {
        let Some(connection) = self.0.connection.borrow().clone() else {
            return;
        };
        let Connection {
            client,
            dialed,
            stranded,
        } = &*connection;
        let mut effect = self.0.effect.subscribe();
        let mut dialed = dialed.lock().await;
        loop {
            let (side, url) = effect.borrow_and_update().clone();
            if dialed.as_deref() == Some(url.as_str()) {
                return;
            }
            *dialed = None;
            tokio::select! {
                moved = reconnect(client, &url) => {
                    if let Err(err) = moved {
                        tracing::warn!(%err, nats = %url, "move to the NATS broker in effect");
                        return;
                    }
                    *dialed = Some(url);
                }
                // Another step came meanwhile. This holds the sender.
                _ = effect.changed() => {}
                () = tokio::time::sleep(MOVE_BACK_WAIT), if side == Side::Prior => {
                    stranded.cancel();
                    return;
                }
            }
        }
    }

    /// Waits until a rollback finds that the broker connection cannot go back: only a new one can.
    pub async fn stranded(&self) {
        let mut connection = self.0.connection.subscribe();
        loop {
            let now = connection.borrow_and_update().clone();
            let stranded = async {
                match &now {
                    Some(now) => now.stranded.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = stranded => return,
                // This holds the sender.
                _ = connection.changed() => {}
            }
        }
    }
}

async fn reconnect(client: &async_nats::Client, url: &str) -> Result<(), String> {
    let failed = |err: &dyn std::fmt::Display| err.to_string();
    let pool = client.set_server_pool(url).await;
    pool.map_err(|err| failed(&err))?;
    client.force_reconnect().await.map_err(|err| failed(&err))
}

/// Settles the saved switch at the agent's start, over `target`, and puts the broker it leaves in `broker`. That may be
/// another one than `ORBIT_NATS_URL`, with which `broker` came.
///
/// # Errors
///
/// As [`hub_switch::startup`]. `broker` then stays as it was, or as the side that was applied last left it.
pub fn start(
    store: &Store,
    target: HubTarget,
    broker: &Broker,
    now: DateTime<Utc>,
) -> anyhow::Result<Startup> {
    let start = hub_switch::startup(store, target.with_broker(broker), &broker.url(), now)?;
    broker.put(Side::Destination, &start.nats_url);
    Ok(start)
}

#[cfg(not(test))]
fn target(ctx: &Context) -> HubTarget {
    HubTarget::system(&ctx.roles)
}

#[cfg(test)]
use bus_tests::target;

/// Runs one step of the switch in its turn.
fn step<T>(
    ctx: &Context,
    run: impl FnOnce(&mut Stager<HubTarget>, DateTime<Utc>) -> anyhow::Result<T>,
) -> Result<T, ActionError> {
    let _turn = hub_switch::exclusive();
    let target = target(ctx).with_broker(&ctx.broker);
    let mut stager = Stager::new(Store::in_state_dir(&ctx.roles.state), target);
    run(&mut stager, Utc::now()).map_err(|err| failure(&err))
}

fn answer(outcome: &Outcome) -> Value {
    json!({
        "phase": outcome.phase,
        "replay": outcome.replay,
        "nats_url": outcome.effective.nats_url,
    })
}

/// `hub_switch.prepare`: persists the switch and its local plan. Changes no endpoint.
pub fn prepare(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let prepare: HubSwitchPrepare = input(params)?;
    let moves_wireguard = prepare.moves_wireguard();
    step(ctx, |stager, now| {
        let current = HubEndpoints::nats(ctx.broker.url());
        let mut out = answer(&stager.prepare(prepare, &current, now)?);
        if moves_wireguard {
            // The key the node keeps: the peers' hub key when this node becomes the hub.
            let key = orbit_agent_vpn::handoff::public_key(stager.endpoints().host())
                .map_err(anyhow::Error::msg)?;
            out["wireguard"] = json!({"public_key": key});
        }
        Ok(out)
    })
}

/// `hub_switch.execute`. The daemon stays on the prior broker, which may still have to carry this answer. [`settled`]
/// moves it once the Hub has that.
pub fn execute(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let named: HubSwitchStep = input(params)?;
    step(ctx, |stager, now| Ok(answer(&stager.switch(&named, now)?)))
}

/// `hub_switch.confirm`.
pub fn confirm(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let named: HubSwitchStep = input(params)?;
    step(ctx, |stager, now| Ok(answer(&stager.confirm(&named, now)?)))
}

/// `hub_switch.rollback`.
pub fn rollback(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let named: HubSwitchStep = input(params)?;
    step(ctx, |stager, _| {
        Ok(answer(&stager.rollback(&named, RollbackReason::Requested)?))
    })
}

/// After the Hub has the answer to an order of `kind`: moves the broker connection to the broker that the order left in
/// effect. A confirmation that came too late rolled the switch back, so a failed order counts too. An order that the
/// journal answers again is safe to follow again.
pub async fn settled(ctx: &Context, kind: &str) {
    if matches!(
        kind,
        action::HUB_SWITCH_EXECUTE | action::HUB_SWITCH_CONFIRM | action::HUB_SWITCH_ROLLBACK
    ) {
        ctx.broker.clone().follow().await;
    }
}

/// The code of an `agent-vpn` refusal: its text before the first `:`.
fn vpn_failure(err: String) -> ActionError {
    let code = err.split(':').next().unwrap_or("vpn.failed").to_owned();
    ActionError::from(err).with_code(code)
}

/// Runs a fence or retirement of the former hub under the role lock, then closes its listener in the firewall.
fn retire_with(
    ctx: &Context,
    params: &Value,
    run: impl FnOnce(&orbit_agent_vpn::Host) -> Result<Value, String>,
) -> Result<Value, ActionError> {
    let order: HubRetirement = input(params)?;
    order
        .validate()
        .map_err(|err| ActionError::coded("hub_switch.input_invalid", err))?;
    let _role_lock = role::lock(&ctx.roles).map_err(ActionError::from)?;
    let host = orbit_agent_vpn::host(ctx.roles.wireguard_interface(), &ctx.roles.prefix)
        .map_err(vpn_failure)?;
    let mut out = firewall::moving(&ctx.roles, &firewall::Sent::Nothing, |close| {
        let out = run(&host)?;
        close()?;
        Ok(out)
    })
    .map_err(vpn_failure)?;
    out["operation_id"] = json!(order.operation_id);
    out["step_id"] = json!(order.step_id);
    Ok(out)
}

/// `vpn.hub_fence`. The private DNS stays.
pub fn fence(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    retire_with(ctx, params, orbit_agent_vpn::fence_hub)
}

/// `vpn.hub_retire`. The private DNS stays. Once the hub is gone the node no longer holds the `vpn` role: its role
/// mark goes, so the node takes `node.wireguard_converge` as any peer. The `dns` mark and its server stay.
pub fn retire(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    retire_with(ctx, params, |host| {
        let mut out = orbit_agent_vpn::retire_hub(host)?;
        let mark = std::path::Path::new(&ctx.roles.role_marks()).join("vpn");
        let forgot = match std::fs::remove_file(&mark) {
            Ok(()) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(format!("vpn.hub_retire_failed: forget role vpn: {err}")),
        };
        out["role_forgotten"] = json!(forgot);
        Ok(out)
    })
}

/// `vpn.hub_handshakes`: the hub's peers as the kernel runs them. Changes nothing.
pub fn handshakes(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let order: HubRetirement = input(params)?;
    order
        .validate()
        .map_err(|err| ActionError::coded("hub_switch.input_invalid", err))?;
    let host = orbit_agent_vpn::host(ctx.roles.wireguard_interface(), &ctx.roles.prefix)
        .map_err(vpn_failure)?;
    orbit_agent_vpn::handoff::handshakes(&host).map_err(vpn_failure)
}

fn broker_failure(code: &str) -> impl Fn(String) -> ActionError + '_ {
    move |err| ActionError::coded(code, err)
}

fn handoff_step(params: &Value) -> Result<BrokerHandoffStep, ActionError> {
    let step: BrokerHandoffStep = input(params)?;
    step.validate()
        .map_err(|err| ActionError::coded("hub_switch.input_invalid", err))?;
    Ok(step)
}

/// How long a fence waits for the stopped broker's process to exit.
const FENCE_EXIT_BUDGET: Duration = Duration::from_secs(90);

/// `broker.passive_install`.
pub fn broker_passive_install(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let order: BrokerPassiveInstall = input(params)?;
    order
        .validate()
        .map_err(|err| ActionError::coded("hub_switch.input_invalid", err))?;
    let _role_lock = role::lock(&ctx.roles).map_err(ActionError::from)?;
    let mut broker = nats::Broker::of(&ctx.roles);
    broker.config = Some(order.config);
    let changed = nats::passive_install(&broker, order.server_name.as_deref(), &nats::System)?;
    Ok(json!({"changed": changed, "running": false, "operation_id": order.operation_id}))
}

/// `broker.handoff_stage`.
pub fn broker_handoff_stage(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let stage: BrokerHandoffStage = input(params)?;
    let handoff = nats::Handoff::in_state_dir(&ctx.roles.state);
    let replay = handoff
        .save_stage(&stage, Utc::now())
        .map_err(broker_failure("broker.stage_refused"))?;
    let mut out = json!({"operation_id": stage.operation_id, "replay": replay});
    if matches!(stage.side, BrokerHandoffSide::Source { .. }) {
        let identity = nats::source_identity(&handoff, &stage)
            .map_err(broker_failure("broker.stage_failed"))?;
        out["certificate_sha256"] = json!(
            identity
                .fingerprint()
                .map_err(broker_failure("broker.stage_failed"))?
        );
    }
    run_staged(&ctx.roles, &stage).map_err(broker_failure("broker.stage_failed"))?;
    Ok(out)
}

/// `broker.source_fence`: fence, then export at once, since no order follows a fence.
pub fn broker_source_fence(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let step = handoff_step(params)?;
    let handoff = nats::Handoff::in_state_dir(&ctx.roles.state);
    let paths = nats::Paths::default();
    let fenced = nats::fence_source(&paths, &handoff, &step, &nats::System, FENCE_EXIT_BUDGET)
        .map_err(broker_failure("broker.fence_failed"))?;
    let manifest = nats::export_store(&paths, &handoff, &step, &nats::System)
        .map_err(broker_failure("broker.export_failed"))?;
    // This agent dialed the broker it just fenced, and no order reaches it any more: it follows the moved broker with
    // the switch the Hub prepared for this Operation. The Hub confirms it once it reaches the destination.
    let switched = self::step(ctx, |stager, now| {
        stager.switch_prepared(step.operation_id, now)
    })?
    .is_some();
    if switched && let Some(link) = &ctx.link {
        link.runtime.spawn(ctx.broker.clone().follow());
    }
    Ok(
        json!({"stopped": fenced.stopped, "replay": fenced.replay, "manifest": manifest, "switched": switched}),
    )
}

/// `broker.export`.
pub fn broker_export(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let step = handoff_step(params)?;
    let manifest = nats::export_store(
        &nats::Paths::default(),
        &nats::Handoff::in_state_dir(&ctx.roles.state),
        &step,
        &nats::System,
    )
    .map_err(broker_failure("broker.export_failed"))?;
    Ok(json!({"manifest": manifest}))
}

/// `broker.pull_import`.
pub fn broker_pull_import(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let step = handoff_step(params)?;
    let manifest = nats::pull_import(
        &nats::Paths::default(),
        &nats::Handoff::in_state_dir(&ctx.roles.state),
        &step,
        &nats::System,
    )
    .map_err(broker_failure("broker.import_failed"))?;
    Ok(json!({"manifest": manifest, "running": false}))
}

/// `broker.activate`.
pub fn broker_activate(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let step = handoff_step(params)?;
    let handoff = nats::Handoff::in_state_dir(&ctx.roles.state);
    let started = nats::activate_broker(&handoff, &step, &nats::System, Utc::now())
        .map_err(broker_failure("broker.activate_failed"))?;
    if let Err(err) = nats::report_accepted(&handoff, &step) {
        tracing::warn!(%err, "tell the source broker that the destination accepts writes");
    }
    Ok(json!({"started": started, "running": true}))
}

/// `broker.retire`.
pub fn broker_retire(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let step = handoff_step(params)?;
    let handoff = nats::Handoff::in_state_dir(&ctx.roles.state);
    let retired = nats::retire_source(&nats::Paths::default(), &handoff, &step, &nats::System)
        .map_err(broker_failure("broker.retire_failed"))?;
    if let Ok(Some(BrokerHandoffStage {
        side: BrokerHandoffSide::Source { listen, .. },
        ..
    })) = handoff.stage()
    {
        // Wakes the listener so it sees the retirement and ends.
        let _ = std::net::TcpStream::connect_timeout(&listen, Duration::from_secs(1));
    }
    Ok(json!({"retired": retired, "masked": true}))
}

/// The staged handoffs this process runs in the background, so a replayed stage or a resume starts each once.
static RUNNING: std::sync::Mutex<Vec<uuid::Uuid>> = std::sync::Mutex::new(Vec::new());

/// Starts what a stage runs on its own: the source's listener, or the destination's pull, import and activation.
fn run_staged(roles: &roles::Settings, stage: &BrokerHandoffStage) -> Result<(), String> {
    let handoff = nats::Handoff::in_state_dir(&roles.state);
    let finished = [
        nats::marker::RETIRED,
        nats::marker::REVOKED,
        nats::marker::ACCEPTED,
    ]
    .iter()
    .any(|m| handoff.marked(m));
    if finished || Utc::now() >= stage.deadline {
        return Ok(());
    }
    let mut running = RUNNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if running.contains(&stage.operation_id) {
        return Ok(());
    }
    let operation = stage.operation_id;
    let release = move || {
        RUNNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|op| *op != operation);
    };
    match &stage.side {
        BrokerHandoffSide::Source { listen, .. } => {
            let listener = std::net::TcpListener::bind(listen)
                .map_err(|err| format!("listen on {listen}: {err}"))?;
            std::thread::Builder::new()
                .name("broker-handoff-source".into())
                .spawn(move || {
                    if let Err(err) = nats::serve_source(&handoff, listener) {
                        tracing::error!(%err, %operation, "serve the broker handoff");
                    }
                    release();
                })
                .map_err(|err| err.to_string())?;
        }
        BrokerHandoffSide::Destination { .. } => {
            let step = BrokerHandoffStep {
                operation_id: operation,
                step_id: stage.step_id.clone(),
            };
            std::thread::Builder::new()
                .name("broker-handoff-destination".into())
                .spawn(move || {
                    // Tries again until the deadline: no order can restart it after the fence.
                    match nats::receive(&nats::Paths::default(), &handoff, &step, &nats::System) {
                        Ok(()) => tracing::info!(%operation, "the moved broker runs here"),
                        Err(err) => tracing::error!(%err, %operation, "receive the moved broker"),
                    }
                    release();
                })
                .map_err(|err| err.to_string())?;
        }
    }
    running.push(operation);
    Ok(())
}

/// Resumes a staged broker handoff after the agent started, before it dials any broker: the fenced source may be the
/// broker it would dial.
pub fn resume_broker_handoff(roles: &roles::Settings) {
    let handoff = nats::Handoff::in_state_dir(&roles.state);
    match handoff.stage() {
        Ok(Some(stage)) => {
            if let Err(err) = run_staged(roles, &stage) {
                tracing::error!(%err, operation = %stage.operation_id, "resume the broker handoff");
            }
        }
        Ok(None) => {}
        Err(err) => tracing::error!(%err, "read the broker handoff stage"),
    }
}

#[cfg(test)]
mod bus_tests;

#[cfg(test)]
mod tests {
    use super::super::tests::ctx;
    use super::*;
    use orbit_proto::ActionRequest;
    use uuid::Uuid;

    fn run(ctx: &Context, kind: &str, params: Value) -> orbit_proto::ActionResult {
        super::super::dispatch(
            ctx,
            &ActionRequest {
                id: Uuid::new_v4(),
                kind: kind.into(),
                params,
            },
        )
    }

    #[test]
    fn hub_switch_kinds_reach_their_typed_actions() {
        let ctx = ctx();
        for kind in [
            action::HUB_SWITCH_PREPARE,
            action::HUB_SWITCH_EXECUTE,
            action::HUB_SWITCH_CONFIRM,
            action::HUB_SWITCH_ROLLBACK,
            action::VPN_HUB_FENCE,
            action::VPN_HUB_RETIRE,
            action::VPN_HUB_HANDSHAKES,
            action::BROKER_PASSIVE_INSTALL,
            action::BROKER_HANDOFF_STAGE,
            action::BROKER_SOURCE_FENCE,
            action::BROKER_EXPORT,
            action::BROKER_PULL_IMPORT,
            action::BROKER_ACTIVATE,
            action::BROKER_RETIRE,
        ] {
            let res = run(&ctx, kind, json!({"unknown": 1}));
            assert_eq!(
                res.error_code.as_deref(),
                Some("hub_switch.input_invalid"),
                "{kind}"
            );
        }
        let step = json!({"operation_id": Uuid::from_u128(1), "step_id": "relocate-vpn"});
        let res = run(&ctx, action::HUB_SWITCH_EXECUTE, step);
        assert_eq!(res.error_code.as_deref(), Some("hub_switch.not_prepared"));
        let res = run(
            &ctx,
            action::VPN_HUB_FENCE,
            json!({"operation_id": Uuid::from_u128(1), "step_id": "a b"}),
        );
        assert_eq!(res.error_code.as_deref(), Some("hub_switch.input_invalid"));
        let _ = std::fs::remove_dir_all(&ctx.roles.state);
    }

    #[test]
    fn hub_switch_nats_only_prepare_and_rollback_over_dispatch() {
        let ctx = ctx();
        let deadline = Utc::now() + chrono::Duration::seconds(300);
        let prepare = json!({
            "operation_id": Uuid::from_u128(2),
            "step_id": "relocate-nats",
            "destination": {"nats_url": "nats://10.9.0.2:4222"},
            "deadline": deadline,
        });
        let res = run(&ctx, action::HUB_SWITCH_PREPARE, prepare.clone());
        assert!(res.ok, "{res:?}");
        assert_eq!(res.output["phase"], "prepared");
        assert_eq!(res.output["nats_url"], "nats://127.0.0.1:4222");
        assert!(res.output.get("wireguard").is_none());
        assert_eq!(
            run(&ctx, action::HUB_SWITCH_PREPARE, prepare).output["replay"],
            true
        );
        let step = json!({"operation_id": Uuid::from_u128(2), "step_id": "relocate-nats"});
        let res = run(&ctx, action::HUB_SWITCH_CONFIRM, step.clone());
        assert_eq!(res.error_code.as_deref(), Some("hub_switch.not_switched"));
        let res = run(&ctx, action::HUB_SWITCH_ROLLBACK, step);
        assert_eq!(res.output["phase"], "rolled_back");
        let _ = std::fs::remove_dir_all(&ctx.roles.state);
    }
}
