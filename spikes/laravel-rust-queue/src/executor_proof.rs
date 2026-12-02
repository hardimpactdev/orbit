//! Managed fixture proof settlement. PHP admits the bound row and runs the existing wire path.
use laravel::axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use laravel::db::AnyTransaction;
use orbit_executor_core::{action::Action, receipt::Line};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const KIND: &str = "executor.proof";
pub const POWER_KIND: &str = "executor.power_proof";
const SLEEP_SCOPE: &str = "fixture-sleep-one-order";

#[derive(Deserialize)]
pub struct Transition {
    operation: i64,
    request_id: String,
    wait: Option<Wait>,
}

#[derive(Deserialize)]
struct Wait {
    status: WaitStatus,
    accepted_ms: Option<f64>,
    line_json: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum WaitStatus {
    Done,
    Partial,
    Failed,
    Refused,
    Timeout,
}

#[derive(laravel::db::FromRow)]
struct Operation {
    kind: String,
    target_id: i64,
    status: String,
    executor_result: Option<String>,
}

impl Operation {
    fn terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "succeeded" | "failed" | "cancelled" | "interrupted"
        )
    }
}

pub async fn start(Json(request): Json<Transition>) -> StatusCode {
    if request.wait.is_some() {
        return StatusCode::BAD_REQUEST;
    }
    match mark_running(&request).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(_) => StatusCode::CONFLICT,
    }
}

pub async fn finish(Json(request): Json<Transition>) -> Response {
    match settle(request).await {
        Ok(Some(reply)) => Json(reply).into_response(),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => StatusCode::CONFLICT.into_response(),
    }
}

/// Claim the writer before reading, so cancellation and the first receipt are read from the current row.
async fn bound(tx: &mut AnyTransaction<'_>, request: &Transition) -> laravel::Result<Operation> {
    use super::engine::fail;

    if request.operation <= 0 || uuid::Uuid::parse_str(&request.request_id).is_err() {
        return Err(fail("executor.proof_identity_invalid"));
    }
    tx.query("update operations set id = id where id = ?")
        .bind(request.operation)
        .statement()
        .await?;
    tx.query(
        "select kind, target_id, status, executor_result from operations
        where id = ? and request_id = ? and operation_version = 1 and target_id > 0 and node_id > 0
        and parent_operation_id is null and lock_key is null and idempotency_key is null
        and triggered_by = 'executor-proof' and json_extract(state, '$.executor_proof_owner') = 'rust'
        and ((kind = ? and target_type = 'node' and node_id = target_id
              and json_extract(input, '$.action') = 'proof.noop')
          or (kind = ? and target_type = 'instance' and json_extract(input, '$.action') = 'sleep'
              and json_extract(state, '$.executor_power_fixture.scope') = ?
              and json_extract(state, '$.executor_power_fixture.instance_id') = target_id
              and json_extract(state, '$.executor_power_fixture.node_id') = node_id))",
    )
    .bind(request.operation)
    .bind(&request.request_id)
    .bind(KIND)
    .bind(POWER_KIND)
    .bind(SLEEP_SCOPE)
    .select_one_as::<Operation>()
    .await?
    .ok_or_else(|| fail("executor.proof_binding_mismatch"))
}

async fn mark_running(request: &Transition) -> laravel::Result<()> {
    let _writer = super::engine::WRITER.lock().await;
    let mut tx = laravel::db::connection("gateway")?.begin().await?;
    let row = bound(&mut tx, request).await?;
    if row.terminal() {
        return Ok(());
    }
    if row.status != "queued" {
        return Err(super::engine::fail("executor.proof_already_started"));
    }
    tx.query(
        "update operations set status = 'running', sequence = sequence + 1,
        started_at = datetime('now'), updated_at = datetime('now') where id = ?",
    )
    .bind(request.operation)
    .statement()
    .await?;
    super::firewall_notices::operation(&mut tx, request.operation, false, true).await?;
    tx.commit().await
}

#[derive(Serialize)]
struct Observed {
    status: WaitStatus,
    line_json: Option<String>,
}

async fn settle(request: Transition) -> laravel::Result<Option<Observed>> {
    let _writer = super::engine::WRITER.lock().await;
    let mut tx = laravel::db::connection("gateway")?.begin().await?;
    let row = bound(&mut tx, &request).await?;
    let observed = request.wait.map(|wait| {
        let accepted = wait.accepted_ms.is_some();
        // The power helper already resolved the first receipt in the stock PHP waiter.
        let first = row.executor_result.as_deref().filter(|_| row.kind == KIND);
        let observed = observed(wait, first);
        let error = verdict(
            &row.kind,
            request.operation,
            row.target_id,
            accepted,
            &observed,
        );
        (observed, error)
    });
    if row.terminal() {
        return Ok(observed.map(|(observed, _)| observed));
    }
    if observed.is_some() && row.status != "running" {
        return Err(super::engine::fail("executor.proof_not_started"));
    }
    let (error, line) = match &observed {
        Some((observed, None)) => (None, observed.line_json.as_deref()),
        Some((_, Some(error))) => (Some(*error), None),
        None => (Some("executor.proof_aborted"), None),
    };
    tx.query(
        "update operations set status = ?, error_code = ?, result = ?, sequence = sequence + 1,
        finished_at = datetime('now'), updated_at = datetime('now') where id = ?",
    )
    .bind(if error.is_some() {
        "failed"
    } else {
        "succeeded"
    })
    .bind(error)
    .bind(line)
    .bind(request.operation)
    .statement()
    .await?;
    super::firewall_notices::operation(&mut tx, request.operation, false, true).await?;
    tx.commit().await?;
    Ok(observed.map(|(observed, _)| observed))
}

/// An empty wait stays empty even if the listener has since recorded a receipt.
fn observed(wait: Wait, first: Option<&str>) -> Observed {
    if let (Some(line), Some(first)) = (&wait.line_json, first)
        && let (Ok(line), Ok(decoded_first)) = (
            serde_json::from_str::<Value>(line),
            serde_json::from_str::<Value>(first),
        )
        && let Ok(status) = serde_json::from_value(decoded_first["status"].clone())
        && without_transport(line) != without_transport(decoded_first)
    {
        return Observed {
            status,
            line_json: Some(first.to_owned()),
        };
    }
    Observed {
        status: wait.status,
        line_json: wait.line_json,
    }
}

fn without_transport(mut line: Value) -> Value {
    if let Some(fields) = line.as_object_mut() {
        fields.remove("repeat");
        fields.remove("node_clock_ms");
    }
    line
}

fn verdict(
    kind: &str,
    id: i64,
    target: i64,
    accepted: bool,
    result: &Observed,
) -> Option<&'static str> {
    match result.status {
        WaitStatus::Done | WaitStatus::Partial if kind == POWER_KIND => return None,
        WaitStatus::Partial => return Some("executor.proof_partial"),
        WaitStatus::Failed => return Some("executor.proof_failed"),
        WaitStatus::Refused => return Some("executor.proof_refused"),
        WaitStatus::Timeout => return Some("executor.proof_timeout"),
        WaitStatus::Done => {}
    }
    if !accepted {
        return Some("executor.proof_not_accepted");
    }
    let matches = result.line_json.as_deref().is_some_and(|line| {
        matches!(
            serde_json::from_str::<Line>(line),
            Ok(Line::Ran(ran)) if ran.reply.operation.as_str() == id.to_string()
                && ran.reply.target.as_str() == target.to_string() && ran.reply.action == Action::ProofNoop
        )
    });
    (!matches).then_some("executor.proof_result_mismatch")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn done(target: &str) -> String {
        json!({"status": "done", "operation": "61", "target": target, "action": "proof.noop",
            "repeat": false, "node_clock_ms": 1000})
        .to_string()
    }

    #[test]
    fn success_requires_acceptance_and_the_exact_binding() {
        let mut result = Observed {
            status: WaitStatus::Done,
            line_json: Some(done("8")),
        };
        assert_eq!(verdict(KIND, 61, 8, true, &result), None);
        assert_eq!(
            verdict(KIND, 61, 8, false, &result),
            Some("executor.proof_not_accepted")
        );
        assert_eq!(
            verdict(KIND, 62, 8, true, &result),
            Some("executor.proof_result_mismatch")
        );
        result.line_json = Some(done("9"));
        assert_eq!(
            verdict(KIND, 61, 8, true, &result),
            Some("executor.proof_result_mismatch")
        );
    }

    #[test]
    fn fixture_sleep_preserves_the_stock_partial_verdict() {
        let mut result = Observed {
            status: WaitStatus::Partial,
            line_json: Some(
                json!({"status": "partial", "action": "sleep", "target": "8",
                "operation": "61", "code": "instance.reclaim_deadline"})
                .to_string(),
            ),
        };
        assert_eq!(verdict(POWER_KIND, 61, 8, false, &result), None);
        assert_eq!(
            verdict(KIND, 61, 8, false, &result),
            Some("executor.proof_partial")
        );
        result.status = WaitStatus::Timeout;
        assert_eq!(
            verdict(POWER_KIND, 61, 8, false, &result),
            Some("executor.proof_timeout")
        );
    }

    #[test]
    fn the_first_receipt_can_supply_a_conflicting_result_but_cannot_extend_the_wait() {
        let raw = Wait {
            status: WaitStatus::Failed,
            accepted_ms: Some(0.0),
            line_json: Some(
                json!({"status": "failed", "code": "executor.result_unencodable"}).to_string(),
            ),
        };
        let first = done("8");
        let result = observed(raw, Some(&first));
        assert_eq!(result.line_json.as_deref(), Some(first.as_str()));
        assert_eq!(verdict(KIND, 61, 8, true, &result), None);

        let timeout = Wait {
            status: WaitStatus::Timeout,
            accepted_ms: Some(0.0),
            line_json: None,
        };
        let result = observed(timeout, Some(&first));
        assert_eq!(result.line_json, None);
        assert_eq!(
            verdict(KIND, 61, 8, true, &result),
            Some("executor.proof_timeout")
        );
    }

    #[test]
    fn transport_fields_keep_the_matching_waited_line() {
        let first = done("8");
        let mut line: Value = serde_json::from_str(&first).unwrap();
        line["repeat"] = json!(true);
        line["node_clock_ms"] = json!(2000);
        let line = line.to_string();
        let wait = Wait {
            status: WaitStatus::Done,
            accepted_ms: Some(0.0),
            line_json: Some(line.clone()),
        };
        assert_eq!(observed(wait, Some(&first)).line_json, Some(line));
    }
}
