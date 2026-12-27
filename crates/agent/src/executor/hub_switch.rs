//! The Hub's orders of a staged hub switch (`hub_switch.*`) and of the former hub's fence and retirement
//! (`vpn.hub_fence`, `vpn.hub_retire`). Each is bound to an Operation and step; the switch itself is
//! [`crate::hub_switch`], which keeps working without these orders once prepared.

use chrono::Utc;
use orbit_proto::ActionError;
use orbit_proto::hub_switch::{
    HubEndpoints, HubRetirement, HubSwitchError, HubSwitchPrepare, HubSwitchStep, RollbackReason,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{Context, firewall, role};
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

fn stager(ctx: &Context) -> Stager<HubTarget> {
    Stager::new(
        Store::in_state_dir(&ctx.roles.state),
        HubTarget::system(&ctx.roles),
    )
}

fn answer(outcome: &Outcome) -> Value {
    json!({
        "phase": outcome.phase,
        "replay": outcome.replay,
    })
}

/// `hub_switch.prepare`: persists the switch and its local plan. Changes no endpoint.
pub fn prepare(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let prepare: HubSwitchPrepare = input(params)?;
    let moves_wireguard = prepare.moves_wireguard();
    let mut stager = stager(ctx);
    // The rendered plan holds the interface the node has.
    let outcome = stager
        .prepare(prepare, &HubEndpoints::default(), Utc::now())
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

/// `hub_switch.execute`. The Hub calls again when the tunnel's change loses this answer, and the journal has it.
pub fn execute(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let step: HubSwitchStep = input(params)?;
    stager(ctx)
        .switch(&step, Utc::now())
        .map(|outcome| answer(&outcome))
        .map_err(|err| failure(&err))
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

/// Runs a fence or retirement of the former hub under the role lock, then projects the firewall.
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
    let mut out = run(&host).map_err(vpn_failure)?;
    firewall::sync(&ctx.roles, None).map_err(vpn_failure)?;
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
    fn hub_switch_prepare_and_rollback_over_dispatch() {
        let ctx = ctx();
        let deadline = Utc::now() + chrono::Duration::seconds(300);
        let prepare = json!({
            "operation_id": Uuid::from_u128(2),
            "step_id": "relocate-vpn",
            "destination": {},
            "deadline": deadline,
        });
        let res = run(&ctx, action::HUB_SWITCH_PREPARE, prepare.clone());
        assert!(res.ok, "{res:?}");
        assert_eq!(res.output["phase"], "prepared");
        assert!(res.output.get("wireguard").is_none());
        assert_eq!(
            run(&ctx, action::HUB_SWITCH_PREPARE, prepare).output["replay"],
            true
        );
        let step = json!({"operation_id": Uuid::from_u128(2), "step_id": "relocate-vpn"});
        let res = run(&ctx, action::HUB_SWITCH_CONFIRM, step.clone());
        assert_eq!(res.error_code.as_deref(), Some("hub_switch.not_switched"));
        let res = run(&ctx, action::HUB_SWITCH_ROLLBACK, step);
        assert_eq!(res.output["phase"], "rolled_back");
        let _ = std::fs::remove_dir_all(&ctx.roles.state);
    }
}
