//! Single-node provider template convergence. The open Operation owns the Mac
//! until the native worker proves cleanup, including after a lost reply.

use orbit_proto::{
    action,
    provider_template::{Inspect, Inspection, Receipt, Refresh, Target},
    rpc,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    JobError, JobResult, OrderReceiptOutcome, cancel, load_step, record_step,
    send_order_receipt_outcome, step_order_id,
};
use crate::{AppState, db::Operation};

const DISPATCH: &str = "provider-template-dispatch";

pub(crate) fn stopped(state: &AppState, node: &str, name: &str) -> bool {
    state.presence.is_online(node)
        && state.node_states.reported(node).is_some_and(|report| {
            report.vm_templates.iter().filter(|n| *n == name).count() == 1
                && !report.vm_observations.values().any(|vm| vm.running)
        })
}

fn failed() -> JobError {
    JobError::coded(
        "provider_template.failed",
        "The Mac did not confirm a verified template refresh.",
    )
}

fn cleaned(output: Value, refresh: &Refresh) -> Option<Receipt> {
    serde_json::from_value::<Receipt>(output)
        .ok()
        .filter(|r| r.refresh == *refresh && r.cleanup_confirmed && r.running_clones == 0)
}

pub(crate) async fn run(state: AppState, target: Target) -> JobResult {
    let request = Inspect {
        operation_id: super::current_operation().ok_or_else(failed)?,
        target,
    };
    let node = &request.target.node;
    // A separate read-only action prevents an old peer ignoring new params
    // and returning an ordinary host-converge success.
    let inspection = cancel::wait(super::send_action(
        &state,
        node,
        action::PROVIDER_TEMPLATE_INSPECT,
        json!(request),
    ))
    .await
    .map_err(|error| {
        if error.code() == rpc::CANCELLED {
            rpc::cancelled()
        } else {
            failed()
        }
    })?;
    let inspection: Inspection = serde_json::from_value(inspection).map_err(|_| failed())?;
    let refresh = inspection.refresh;
    if refresh.request != request
        || refresh.template_id.is_nil()
        || !inspection.stopped
        || inspection.running_vms != 0
        || !stopped(&state, node, &request.target.name)
    {
        return Err(failed());
    }
    // A crash before this commit cannot have booted anything. From here on
    // even a timeout needs an operation-specific fence and VM readback.
    record_step(DISPATCH, &json!(refresh)).await?;
    let kind = action::PROVIDER_TEMPLATE_REFRESH;
    let result = send_order_receipt_outcome(
        &state,
        node,
        kind,
        json!(refresh),
        step_order_id(kind, "refresh"),
    )
    .await;
    let mut error = failed();
    match result {
        Ok(OrderReceiptOutcome::FencedPreStart) => return Err(rpc::cancelled()),
        Ok(OrderReceiptOutcome::Receipt(receipt)) => {
            if receipt.error_code.as_deref() == Some(rpc::CANCELLED) {
                error = rpc::cancelled();
            }
            if let Some(proof) = cleaned(receipt.output, &refresh) {
                if receipt.ok && proof.verified_and_promoted {
                    return Ok(json!(proof));
                }
                return Err(error);
            }
        }
        Err(_) => {}
    }
    reconcile(&state, &refresh).await;
    Err(error)
}

/// Never replay a possibly delivered refresh. The stored step fixes the
/// original VM identity even if a different VM now has the same name.
pub(crate) async fn recover(state: AppState, op: Operation) -> JobResult {
    let mut changes = state.presence.changes();
    loop {
        match load_step(DISPATCH).await {
            Ok(None) => return Err(failed()),
            Ok(Some(value)) => {
                if let Ok(refresh) = serde_json::from_value::<Refresh>(value)
                    && refresh.request.operation_id == op.id
                    && refresh.request.target.node == op.node
                    && json!(refresh.request.target) == op.input["provider_template"]
                {
                    reconcile(&state, &refresh).await;
                    return Err(failed());
                }
            }
            Err(_) => {}
        }
        tracing::error!(operation = %op.id, "cannot read provider template dispatch, retaining Mac capacity");
        let _ = changes.changed().await;
    }
}

async fn reconcile(state: &AppState, refresh: &Refresh) {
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
            && cleaned(output, refresh).is_some()
        {
            return;
        }
        let _ = changes
            .wait_for(|_| state.presence.is_online(node) && state.presence.last_seen(node) != seen)
            .await;
    }
}
