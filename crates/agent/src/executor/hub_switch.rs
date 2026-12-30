//! The Hub's orders of a staged hub switch (`hub_switch.*`), of the former hub's fence and retirement
//! (`vpn.hub_fence`, `vpn.hub_retire`) and of a broker handoff (`broker.*`). Each is bound to an Operation and step;
//! the switch itself is [`crate::hub_switch`], which keeps working without these orders once prepared.
//!
//! The broker orders are thin: they read their typed params and call the Context- and NATS-free host primitives in
//! [`roles::nats`]. Since no order arrives after the source is fenced, the stage starts what runs afterwards on its
//! own: the source's HTTPS listener and the destination's pull, import and activation. A restarted agent resumes them
//! ([`resume_broker_handoff`]) before it dials any broker.

use chrono::Utc;
use orbit_proto::ActionError;
use orbit_proto::hub_switch::{
    BrokerHandoffSide, BrokerHandoffStage, BrokerHandoffStep, BrokerPassiveInstall, HubEndpoints,
    HubRetirement, HubSwitchError, HubSwitchPhase, HubSwitchPrepare, HubSwitchStep, RollbackReason,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::roles::nats;
use super::{Context, firewall, role, roles};
use crate::hub_switch::{HubTarget, Outcome, Stager, Store};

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

fn target(ctx: &Context) -> HubTarget {
    let mut target = HubTarget::system(&ctx.roles);
    // The broker the daemon dialed: applying the same one again moves nothing.
    target.nats_url = Some(ctx.nats_url.clone());
    target
}

/// A switch the running daemon follows at once instead of at its next start.
fn stager(ctx: &Context) -> Stager<HubTarget> {
    let mut target = target(ctx);
    if let Some(link) = &ctx.link
        && let Ok(client) = link.nats()
    {
        let (runtime, client) = (link.runtime.clone(), client.clone());
        target = target.with_reconnect(move |url| {
            runtime.spawn(reconnect(client.clone(), url.to_owned()));
            Ok(())
        });
    }
    Stager::new(Store::in_state_dir(&ctx.roles.state), target)
}

async fn reconnect(client: async_nats::Client, url: String) {
    if let Err(err) = client.set_server_pool(url.as_str()).await {
        tracing::warn!(%err, nats = %url, "set the switched NATS broker");
        return;
    }
    if let Err(err) = client.force_reconnect().await {
        tracing::warn!(%err, nats = %url, "reconnect to the switched NATS broker");
    }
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
    let mut stager = stager(ctx);
    let current = HubEndpoints::nats(ctx.nats_url.clone());
    let outcome = stager
        .prepare(prepare, &current, Utc::now())
        .map_err(|err| failure(&err))?;
    let mut out = answer(&outcome);
    if moves_wireguard {
        // The key the node keeps: the peers' hub key when this node becomes the hub.
        let key = orbit_agent_vpn::handoff::public_key(stager.endpoints().host())
            .map_err(|err| ActionError::coded("hub_switch.failed", err))?;
        out["wireguard"] = json!({"public_key": key});
    }
    Ok(out)
}

/// `hub_switch.execute`. The daemon stays on the prior broker, which still has to carry this answer. [`follow`] moves it
/// once the receipt is stored.
pub fn execute(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let step: HubSwitchStep = input(params)?;
    Stager::new(Store::in_state_dir(&ctx.roles.state), target(ctx))
        .switch(&step, Utc::now())
        .map(|outcome| answer(&outcome))
        .map_err(|err| failure(&err))
}

/// Moves the running daemon to the broker of the switch it has taken and answered. A switch that rolled back or was
/// confirmed meanwhile moves nothing, so an execute order the journal answers again is safe to follow again.
pub async fn follow(ctx: &Context) {
    let Some(client) = ctx.link.as_ref().and_then(|link| link.uplink.nats()) else {
        return;
    };
    match Store::in_state_dir(&ctx.roles.state).load() {
        Ok(Some(state)) if state.phase == HubSwitchPhase::Switched => {
            reconnect(client.clone(), state.effective().nats_url.clone()).await;
        }
        Ok(_) => {}
        Err(err) => tracing::warn!(err = format!("{err:#}"), "read the hub switch to follow"),
    }
}

/// `hub_switch.confirm`.
pub fn confirm(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let step: HubSwitchStep = input(params)?;
    stager(ctx)
        .confirm(&step, Utc::now())
        .map(|outcome| answer(&outcome))
        .map_err(|err| failure(&err))
}

/// `hub_switch.rollback`.
pub fn rollback(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let step: HubSwitchStep = input(params)?;
    stager(ctx)
        .rollback(&step, RollbackReason::Requested)
        .map(|outcome| answer(&outcome))
        .map_err(|err| failure(&err))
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
const FENCE_EXIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(90);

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
    let switched = stager(ctx)
        .switch_prepared(step.operation_id, Utc::now())
        .map_err(|err| failure(&err))?
        .is_some();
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
        let _ = std::net::TcpStream::connect_timeout(&listen, std::time::Duration::from_secs(1));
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
mod tests {
    use super::super::tests::ctx;
    use super::*;
    use orbit_proto::{ActionRequest, action};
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
