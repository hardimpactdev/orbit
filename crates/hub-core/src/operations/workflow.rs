//! Sends, recalls and cancels `instance.workflow_run` orders. The order runs at most once on its node, so a caller that
//! lost the answer recalls it by the order id it recorded and never sends the order again.

use std::time::Duration;

use orbit_proto::instance_workflow::{WorkflowReply, WorkflowRun, error_code};
use orbit_proto::rpc::{CancelOrder, CancelOrderReply};
use orbit_proto::{ActionResult, action};

use super::{
    ACTION_TIMEOUT, JobError, call_retry_window, recall_order_journal, seal_recipient, send_order,
};
use crate::{AppState, db::instances};

/// Sends `run` to `node` as order `order_id` ([`super::step_order_id`]), sealed to the node's key, and answers its checked
/// receipt. When the job is cancelled, the order is fenced before it starts or its running workflow is stopped.
///
/// # Errors
/// `workflow.input_invalid` or `workflow.instance_unrestricted` before anything is sent, `workflow.invalid_reply` for an answer that is not this run's
/// receipt, or the order's own failure.
pub async fn send_workflow_run(
    state: &AppState,
    node: &str,
    run: &WorkflowRun,
    order_id: String,
) -> Result<WorkflowReply, JobError> {
    run.validate()?;
    // The agent checks its container too; here the token does not even leave the Hub.
    let restricted = match i64::try_from(run.instance_id) {
        Ok(id) => instances::restricted_guest(id)
            .await
            .map_err(super::db_err)?,
        Err(_) => false,
    };
    if !restricted {
        return Err(JobError::coded(
            error_code::INSTANCE_UNRESTRICTED,
            "A workflow runs only in a restricted task Instance.",
        ));
    }
    let params = serde_json::to_value(run)
        .map_err(|_| JobError::from("the workflow order could not be encoded"))?;
    let kind = action::INSTANCE_WORKFLOW_RUN;
    // `send_order` zeroizes the params, which hold the token, before it waits.
    let output = Box::pin(send_order(state, node, kind, params, order_id)).await?;
    WorkflowReply::parse(output, &run.request_id, &run.expected_base_commit)
}

/// Reads the stored answer of the run `request_id` from `base_commit`, sent earlier as `order_id`. Nothing runs: an order
/// the node was running when its agent stopped answers `operation.interrupted`, and one it never saw is refused as expired.
///
/// # Errors
/// As [`send_workflow_run`], and `operation.timed_out` while the order still runs.
pub async fn recall_workflow_run(
    state: &AppState,
    node: &str,
    order_id: &str,
    request_id: &str,
    base_commit: &str,
    timeout: Duration,
) -> Result<WorkflowReply, JobError> {
    let kind = action::INSTANCE_WORKFLOW_RUN;
    let output = recall_order_journal(state, node, kind, order_id, timeout)
        .await
        .and_then(ActionResult::into_result)?;
    WorkflowReply::parse(output, request_id, base_commit)
}

/// Cancels order `order_id` outside the job that sent it, such as after a Hub restart. `Fenced` proves that it never ran
/// and never will; `Signaled` that its workflow is being stopped; `Finished` that [`recall_workflow_run`] has its answer.
///
/// # Errors
/// An invalid order id, a node without a seal key, or a node that did not answer.
pub async fn cancel_workflow_run(
    state: &AppState,
    node: &str,
    order_id: &str,
) -> Result<CancelOrderReply, JobError> {
    super::check_order_id(order_id)?;
    let recipient = seal_recipient(node).await?;
    let call = CancelOrder {
        id: order_id.to_owned(),
        kind: action::INSTANCE_WORKFLOW_RUN.to_owned(),
    };
    let window = call_retry_window(state, node);
    state
        .bus
        .call_retrying(node, &recipient, &call, ACTION_TIMEOUT, window)
        .await
        .map_err(JobError::from)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use orbit_proto::rpc::Call as _;
    use serde_json::{Value, json};

    use super::*;
    use crate::bus::fake::Agent;

    const TOKEN: &str = "ghs_syntheticWorkflowToken0123456789";
    const NODE: &str = "nick";

    fn run(instance: i64, request: &str) -> WorkflowRun {
        WorkflowRun::parse(&json!({
            "instance_id": instance, "request_id": request, "branch": "task",
            "expected_base_commit": "a".repeat(40), "source_repo": "example/maintenance",
            "source_commit": "b".repeat(40), "source_token": TOKEN, "workflow": "upgrade",
            "context": {
                "project_id": 3, "project_slug": "shop", "repo": "example/shop", "default_branch": "main",
                "orbit_run_id": 42, "orbit_schedule_id": 5, "idempotency_key": null,
            },
            "inputs": {}, "timeout_seconds": 600,
        }))
        .unwrap()
    }

    /// Answers a `noop` for each request, but as a failed runner for `failed`.
    fn answer(kind: &str, params: &Value) -> Result<Value, JobError> {
        match kind {
            action::INSTANCE_WORKFLOW_RUN => Ok(json!({
                "receipt": {
                    "schema_version": 1, "request_id": params["request_id"], "outcome": "noop",
                    "base_commit": params["expected_base_commit"], "head_commit": null,
                    "changed_files": [], "ecosystems": [], "package_summary": null, "patch_sha256": null,
                    "patch_bytes": 0, "failed_command": null, "exit_code": null,
                    "sanitized_summary": "Nothing to upgrade.", "evidence_excerpt": null,
                    "evidence_truncated": false, "pr_title": null, "pr_body": null,
                },
                "output_tail": "", "process_exit_code": i32::from(params["request_id"] == "failed"),
            })),
            CancelOrder::KIND => Ok(json!(CancelOrderReply::Signaled)),
            other => panic!("unexpected {other}"),
        }
    }

    /// The Hub, its node's agent and a restricted Instance on that node.
    async fn fleet(app: &laravel::Application) -> (AppState, Arc<Agent>, i64) {
        let mut state = (*crate::api::tests::state(app).await).clone();
        let agent = Agent::new(answer);
        state.bus = Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix)
                .with_agent(Arc::clone(&agent)),
        );
        crate::db::insert_node(NODE, "h", &[], chrono::Utc::now())
            .await
            .unwrap();
        crate::db::record_seal_key(NODE, &agent.seal_key(NODE))
            .await
            .unwrap();
        let id = crate::testing::instance_on(NODE, "shop", "laravel-app", "active").await;
        instances::restrict_guest(id).await.unwrap();
        (state, agent, id)
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_run_is_sent_sealed_once_and_recalled_without_running_again(
        app: laravel::Application,
    ) {
        let (state, agent, instance) = fleet(&app).await;
        let run = run(instance, "run-1");
        let id = "op.instance.workflow-run.0";
        let sent = send_workflow_run(&state, NODE, &run, id.into())
            .await
            .unwrap();
        assert_eq!(sent.receipt.request_id, "run-1");
        let wire = serde_json::to_string(&agent.wire_orders()[0].order).unwrap();
        assert!(!wire.contains(TOKEN) && !wire.contains("maintenance"));
        assert_eq!(agent.runs()[0].params["source_token"], TOKEN);

        let recall = async |id: &str, request: &str| {
            let base = &run.expected_base_commit;
            recall_workflow_run(&state, NODE, id, request, base, Duration::from_secs(5)).await
        };
        assert_eq!(recall(id, "run-1").await.unwrap(), sent);
        assert_eq!(
            recall(id, "run-2").await.unwrap_err().code(),
            error_code::INVALID_REPLY
        );
        assert!(recall("op.never-sent.0", "run-1").await.is_err());
        assert_eq!(agent.runs().len(), 1, "a recall runs nothing");
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_bad_order_is_not_sent_and_a_failed_runner_is_not_believed(
        app: laravel::Application,
    ) {
        let (state, agent, instance) = fleet(&app).await;
        let mut bad = run(instance, "run-1");
        bad.workflow = "../x".into();
        let error = send_workflow_run(&state, NODE, &bad, "op.a.0".into())
            .await
            .unwrap_err();
        assert_eq!(error.code(), error_code::INPUT_INVALID);
        // The Project's ordinary Instance in place of its task copy.
        let ordinary = crate::testing::instance_on(NODE, "blog", "laravel-app", "active").await;
        let error = send_workflow_run(&state, NODE, &run(ordinary, "run-1"), "op.a.0".into())
            .await
            .unwrap_err();
        assert_eq!(error.code(), error_code::INSTANCE_UNRESTRICTED);
        assert!(agent.wire_orders().is_empty());

        let error = send_workflow_run(&state, NODE, &run(instance, "failed"), "op.a.1".into())
            .await
            .unwrap_err();
        assert_eq!(error.code(), error_code::INVALID_RECEIPT_EXIT_CODE);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_cancel_names_the_exact_order(app: laravel::Application) {
        let (state, agent, _) = fleet(&app).await;
        let id = "op.instance.workflow-run.0";
        let reply = cancel_workflow_run(&state, NODE, id).await.unwrap();
        assert_eq!(reply, CancelOrderReply::Signaled);
        assert_eq!(
            agent.runs()[0].params,
            json!({"id": id, "kind": action::INSTANCE_WORKFLOW_RUN})
        );
        let error = cancel_workflow_run(&state, NODE, "../x").await.unwrap_err();
        assert_eq!(error.code(), "operation.order_id_invalid");
        assert_eq!(agent.runs().len(), 1);
    }
}
