//! Single-node provider template convergence. The Operation waits `queued` in the Mac FIFO and
//! holds nothing. At its turn it turns `running`, so its Mac takes no new task, and waits for the
//! Mac's running task VMs to end. Then it holds the node and refreshes the template. It keeps the
//! Mac until the native worker proves cleanup, including after a lost reply.

use orbit_proto::{
    action,
    provider_template::{Inspect, Inspection, Install, Receipt, Refresh, Target},
    rpc,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    JobError, JobResult, OrderReceiptOutcome, cancel, kind, load_step, record_step,
    send_order_receipt_outcome, step_order_id,
};
use crate::{
    AppState,
    db::{self, Operation, Status},
};

use super::kinds::PROVIDER_TEMPLATE_DISPATCH as DISPATCH;

/// The Mac is online and reports exactly one VM template `name`.
pub(crate) fn reported(state: &AppState, node: &str, name: &str) -> bool {
    state.presence.is_online(node)
        && state
            .node_states
            .reported(node)
            .is_some_and(|report| report.vm_templates.iter().filter(|n| *n == name).count() == 1)
}

/// The Mac reports no running task VM.
fn quiet(state: &AppState, node: &str) -> bool {
    state
        .node_states
        .reported(node)
        .is_some_and(|report| !report.vm_observations.values().any(|vm| vm.running))
}

const FAILED: &str = "provider_template.failed";

/// The refresh changed nothing, and why. The Mac's own reasons are fixed phrases; the Operation's
/// outcome is redacted like every other failure text.
fn failed(reason: &str) -> JobError {
    let reason = reason
        .strip_prefix(FAILED)
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or(reason);
    JobError::coded(FAILED, format!("The Mac kept its old template: {reason}"))
}

/// The Hub lost sight of a sent refresh, and the Mac's readback shows no promoted template.
fn interrupted(cause: &str) -> JobError {
    JobError::coded(
        "provider_template.interrupted",
        format!("The Mac kept its old template: {cause} before the refresh finished."),
    )
}

fn cleaned(output: Value, refresh: &Refresh) -> Option<Receipt> {
    serde_json::from_value::<Receipt>(output)
        .ok()
        .filter(|r| r.refresh == *refresh && r.cleanup_confirmed && r.running_clones == 0)
}

/// A verified template the Mac promoted, or found current, is the refresh's success.
fn outcome(proof: Receipt, error: JobError) -> JobResult {
    if proof.verified_and_promoted {
        Ok(json!(proof))
    } else {
        Err(error)
    }
}

/// The task pool's answer about `node`, in one transaction with the claim it allows.
async fn pool_check(
    state: &AppState,
    id: Uuid,
    target: &Target,
    turn: bool,
) -> Result<bool, JobError> {
    crate::api::transaction(async || {
        let op = db::get_operation(id).await?;
        let status = op.map(|op| op.status);
        if turn && status == Some(Status::Running) {
            return Ok(true);
        }
        let host = laravel::resolve::<dyn orbit_extension::Host>().await?;
        let nodes = host.mac_task_nodes().await?;
        // Taking the Mac out of the pool ends the wait, or it would keep its place ahead of later
        // tasks for good.
        let (Some(facts), Some(pool), true) = (
            nodes
                .iter()
                .find(|node| node.name == target.node && node.in_mac_task_pool()),
            crate::extensions::registry().find("tasks"),
            db::extensions::is_enabled("tasks").await?,
        ) else {
            return Err(crate::api::ApiError::conflict(
                "provider_template.unavailable",
                "The Mac left the task pool before its template refresh.",
            ));
        };
        if turn {
            // A queued refresh does not hold a Hub release back, so it waits in turn: it keeps its place until the
            // release settled. Read in the claim's transaction, as the release reads for a running converge.
            if crate::hub_release::records::active().await? {
                return Ok(false);
            }
            let claimed = status == Some(Status::Queued)
                && pool.provider_template_turn(&nodes, &id.to_string()).await?
                && db::claim_operation_in_tx(id).await?;
            if claimed {
                // Later tasks may now use the Macs that share this one's work.
                orbit_hub_core::extensions::vm_capacity_raised(&target.node).await?;
            }
            return Ok(claimed);
        }
        Ok(pool.provider_template_idle(facts).await? && quiet(state, &target.node))
    })
    .await
    .map_err(|error| JobError::coded(error.code, error.message))
}

/// Checks again after each released Operation and each report from the Mac, until `check` holds.
async fn wait_until(
    state: &AppState,
    id: Uuid,
    target: &Target,
    turn: bool,
) -> Result<(), JobError> {
    let node = &target.node;
    let mut presence = state.presence.changes();
    loop {
        let mut releases = state.locks.releases(None);
        let seen = state.presence.last_seen(node);
        if pool_check(state, id, target, turn).await? {
            return Ok(());
        }
        cancel::wait(async {
            tokio::select! {
                _ = releases.next() => {}
                _ = presence.wait_for(|_| state.presence.last_seen(node) != seen) => {}
            }
            Ok(())
        })
        .await?;
    }
}

pub(crate) async fn run(state: AppState, target: Target) -> JobResult {
    let id = super::current_operation()
        .ok_or_else(|| failed("the refresh runs outside its Operation"))?;
    // Tasks queued earlier go first. From its turn on the Mac takes no new task; its running
    // and parked tasks go on, and the refresh waits until none is left.
    wait_until(&state, id, &target, true).await?;
    wait_until(&state, id, &target, false).await?;
    super::hold_node(&state, id, kind::NODE_CONVERGE, &target.node).await?;
    if !pool_check(&state, id, &target, false).await? {
        return Err(failed("the Mac became busy before the refresh started"));
    }
    // The wait can outlast a rollout that went back.
    let op = db::get_operation(id)
        .await
        .map_err(super::db_err)?
        .ok_or_else(|| failed("its Operation is gone"))?;
    let target = take_approved(&op, target).await?;
    refresh(&state, id, target).await
}

async fn refresh(state: &AppState, id: Uuid, target: Target) -> JobResult {
    let request = Inspect {
        operation_id: id,
        target,
    };
    let node = &request.target.node;
    // A separate read-only action prevents an old peer ignoring new params
    // and returning an ordinary host-converge success.
    let inspection = cancel::wait(super::send_action(
        state,
        node,
        action::PROVIDER_TEMPLATE_INSPECT,
        json!(request),
    ))
    .await
    .map_err(|error| {
        if error.code() == rpc::CANCELLED {
            rpc::cancelled()
        } else {
            failed(error.message())
        }
    })?;
    let inspection: Inspection = serde_json::from_value(inspection)
        .map_err(|_| failed("its agent cannot inspect a template"))?;
    let refresh = inspection.refresh;
    if refresh.request != request
        || refresh.template_id.is_nil()
        || !inspection.stopped
        || inspection.running_vms != 0
        || !quiet(state, node)
    {
        return Err(failed(
            "the template or its VMs changed before the refresh started",
        ));
    }
    // A crash before this commit cannot have booted anything. From here on
    // even a timeout needs an operation-specific fence and VM readback.
    record_step(DISPATCH, &json!(refresh)).await?;
    let kind = action::PROVIDER_TEMPLATE_REFRESH;
    let result = send_order_receipt_outcome(
        state,
        node,
        kind,
        json!(refresh),
        step_order_id(kind, "refresh"),
    )
    .await;
    let error = match result {
        Ok(OrderReceiptOutcome::FencedPreStart) => return Err(rpc::cancelled()),
        Ok(OrderReceiptOutcome::Receipt(receipt)) => {
            let error = if receipt.error_code.as_deref() == Some(rpc::CANCELLED) {
                rpc::cancelled()
            } else {
                failed(
                    receipt
                        .error
                        .as_deref()
                        .unwrap_or("its receipt does not prove this refresh"),
                )
            };
            if let Some(proof) = cleaned(receipt.output, &refresh) {
                if receipt.ok {
                    return outcome(proof, error);
                }
                return Err(error);
            }
            error
        }
        Err(_) => interrupted("the Mac's answer was lost"),
    };
    outcome(reconcile(state, &refresh).await, error)
}

/// A refresh that sent nothing yet installs what the Hub approves now, whatever it approved when the refresh was
/// recorded: a withdrawn set never reaches a template. Recording it first keeps a repeated request on this Operation.
async fn take_approved(op: &Operation, mut target: Target) -> Result<Target, JobError> {
    let Some(approved) = db::provider_approval::load()
        .await
        .map_err(super::db_err)?
        .mac_clis()
    else {
        return Ok(target);
    };
    if target.provider_clis() == Some(&approved) {
        return Ok(target);
    }
    target.install = Install::ProviderClis(Box::new(approved));
    target.recipe_revision = crate::hub_release::VERSION.to_owned();
    db::sql("UPDATE operations SET params = ?2 WHERE id = ?1")
        .map_err(super::db_err)?
        .bind(op.id.to_string())
        .bind(json!({"provider_template": target}).to_string())
        .statement()
        .await
        .map_err(super::db_err)?;
    Ok(target)
}

/// Never replay a possibly delivered refresh. The stored step fixes the
/// original VM identity even if a different VM now has the same name.
/// A refresh that sent nothing yet keeps its place: queued, or held for its Mac.
pub(crate) async fn recover(state: AppState, op: Operation) -> JobResult {
    let target: Target = serde_json::from_value(op.input["provider_template"].clone())
        .map_err(|_| failed("its recorded target cannot be read"))?;
    let mut changes = state.presence.changes();
    loop {
        match load_step(DISPATCH).await {
            Ok(None) => {
                let target = take_approved(&op, target).await?;
                return run(state, target).await;
            }
            Ok(Some(value)) => {
                if let Ok(refresh) = serde_json::from_value::<Refresh>(value)
                    && refresh.request.operation_id == op.id
                    && refresh.request.target.name == target.name
                    && refresh.request.target.node == op.node
                {
                    cancel::settling(super::hold_node(
                        &state,
                        op.id,
                        kind::NODE_CONVERGE,
                        &op.node,
                    ))
                    .await?;
                    return outcome(
                        reconcile(&state, &refresh).await,
                        interrupted("the Hub restarted"),
                    );
                }
            }
            Err(_) => {}
        }
        tracing::error!(operation = %op.id, "cannot read provider template dispatch, retaining Mac capacity");
        let _ = changes.changed().await;
    }
}

/// Reads back the refresh until the Mac proves cleanup, and answers its proof.
async fn reconcile(state: &AppState, refresh: &Refresh) -> Receipt {
    let node = &refresh.request.target.node;
    let mut changes = state.presence.changes();
    loop {
        let seen = state.presence.last_seen(node);
        // Each readback needs a fresh order ID. A journaled "still running"
        // reply from an earlier attempt says nothing about cleanup now.
        if state.presence.is_online(node)
            && let Ok(output) = cancel::settling(super::send_order(
                state,
                node,
                action::PROVIDER_TEMPLATE_RECONCILE,
                json!(refresh),
                step_order_id(
                    action::PROVIDER_TEMPLATE_RECONCILE,
                    &Uuid::new_v4().simple().to_string(),
                ),
            ))
            .await
            && let Some(proof) = cleaned(output, refresh)
        {
            return proof;
        }
        let _ = changes
            .wait_for(|_| state.presence.last_seen(node) != seen)
            .await;
    }
}
