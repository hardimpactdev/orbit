//! Shared receipt-bound publication and acknowledgement rules used by the signed worker.
use orbit_executor_core::{
    executor::ORDER_EXPIRED,
    journal::{DONE_RETENTION_MS, Outcome},
    order::MAX_EXPIRY_AHEAD_MS,
    receipt::Line,
};
use serde_json::{Value, json};

use super::{
    StepRow, WRITER, claim, ensure_node, gateway_db, headers, now, now_ms, prepare_signed, publish,
    schedule_deadline,
};

pub(super) fn within_replay_window(first: Option<i64>, next: i64) -> bool {
    first.is_none_or(|first| next <= first - MAX_EXPIRY_AHEAD_MS as i64 + DONE_RETENTION_MS as i64)
}

/// Keep the same step identity after any possible first publication. A send or ACK failure leaves the
/// claim and resend deadline intact. Only a terminal receipt can clear a published step.
pub(super) async fn publish_step(
    id: i64,
    step: &StepRow,
    input: Value,
    fence: &str,
) -> laravel::Result<bool> {
    let (wire, nonce, expiry) = match prepare_signed(id, step, input)? {
        Ok(signed) => signed,
        Err(_) => return fail_unpublished(step).await,
    };
    schedule_deadline(
        id,
        &step.name,
        step.sends,
        step.resend_at_ms.unwrap_or_default(),
    )
    .await?;
    ensure_node(step.node_id).await?;
    {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        claim(&mut tx, id).await?;
        let expiry = expiry as i64;
        if now_ms() >= expiry || !within_replay_window(step.first_order_expires_ms, expiry) {
            return Ok(false);
        }
        let changed = tx.query("update operation_engine_steps
            set first_order_expires_ms=coalesce(first_order_expires_ms,?), updated_at=?
            where id=? and status='sent' and sends=? and resend_at_ms is not null
            and exists (select 1 from operations where id=? and lock_key=? and status='running'
                and json_extract(state,'$.engine.owner')='rust'
                and json_extract(state,'$.swamp_run_id')='engine-' || operations.id
                and json_extract(state,'$.engine.finished_ms') is null
                and (operation_engine_steps.first_order_expires_ms is not null or operation_engine_steps.on_failure=1
                    or (cancel_requested_at is null and not exists (select 1 from operation_engine_steps failed
                        where failed.operation_id=operations.id and failed.status='failed'
                        and failed.on_failure=0 and failed.optional=0))))")
            .bind(expiry).bind(now()).bind(step.id).bind(step.sends).bind(id).bind(fence)
            .statement().await?.rows_affected();
        if changed != 1 {
            return Ok(false);
        }
        tx.commit().await?;
    }
    publish(
        orbit_nats::subjects::node_orders(&crate::engine::node_id(step.node_id)?),
        headers(&[("Nats-Msg-Id", nonce.clone())]),
        wire.into_bytes(),
    )
    .await?;
    tracing::info!(operation = id, step = %step.name, nonce, expires_ms = expiry, sends = step.sends, "order published");
    Ok(false)
}

pub(super) async fn fail_unpublished(step: &StepRow) -> laravel::Result<bool> {
    let _writer = WRITER.lock().await;
    let affected = gateway_db()?
        .query(
            "update operation_engine_steps
        set status='failed', error_code='engine.order_invalid', done_ms=?, updated_at=?
        where id=? and status='sent' and sends=? and first_order_expires_ms is null",
        )
        .bind(now_ms())
        .bind(now())
        .bind(step.id)
        .bind(step.sends)
        .statement()
        .await?
        .rows_affected();
    Ok(affected > 0)
}

pub(super) enum Receipt {
    Done(String),
    Failed {
        code: String,
        detail: Option<String>,
    },
}

pub(super) fn result(
    step: &StepRow,
    line: &Line,
    identity: &str,
    success: &str,
    evidence: impl FnOnce(&str) -> bool,
) -> Option<Receipt> {
    if step.first_order_expires_ms.is_none() || line.operation() != Some(identity) {
        return None;
    }
    let reply = match line {
        Line::Ran(ran) => &ran.reply,
        Line::Refused(refused) if refused.reason == "replayed_nonce" => {
            &refused.first.as_ref()?.as_ref()?.reply
        }
        Line::Unrun(unrun)
            if unrun
                .action
                .is_some_and(|action| action.to_string() == step.action)
                && unrun
                    .target
                    .as_ref()
                    .is_some_and(|target| target.to_string() == step.target) =>
        {
            return failure(&unrun.code, None);
        }
        _ => return None,
    };
    if reply.operation.as_str() != identity
        || reply.action.to_string() != step.action
        || reply.target.to_string() != step.target
    {
        return None;
    }
    match &reply.outcome {
        Outcome::Applied { changes } if success == "applied" => {
            Some(Receipt::Done(changes.to_string()))
        }
        Outcome::Output { stdout } if success == "output" && evidence(stdout) => {
            Some(Receipt::Done(stdout.clone()))
        }
        Outcome::Failed { code, detail } => failure(code, detail.as_deref()),
        Outcome::Output { .. } | Outcome::Done | Outcome::Applied { .. } => {
            failure("engine.receipt_invalid", None)
        }
        _ => None,
    }
}

fn bounded(value: &str, bytes: usize) -> String {
    value[..value.floor_char_boundary(bytes.min(value.len()))].into()
}

fn failure(code: &str, detail: Option<&str>) -> Option<Receipt> {
    if code == ORDER_EXPIRED || code.starts_with("blob.") {
        return None;
    }
    Some(Receipt::Failed {
        code: bounded(
            if code.is_empty() {
                "executor.failed"
            } else {
                code
            },
            128,
        ),
        detail: detail
            .filter(|detail| !detail.is_empty())
            .map(|text| bounded(text, 4096)),
    })
}

pub(super) async fn record(
    tx: &mut laravel::db::AnyTransaction<'_>,
    step: &StepRow,
    receipt: Receipt,
) -> laravel::Result<()> {
    use super::step_update;

    if matches!(step.status.as_str(), "done" | "failed") {
        return step_update(tx, step.id, "late = late + 1", vec![]).await;
    }
    match receipt {
        Receipt::Done(output) => {
            step_update(
                tx,
                step.id,
                "status='done', done_ms=?, output=?",
                vec![json!(now_ms()), json!(output)],
            )
            .await
        }
        Receipt::Failed { code, detail } => {
            step_update(
                tx,
                step.id,
                "status='failed', done_ms=?, error_code=?, error_detail=?",
                vec![json!(now_ms()), json!(code), json!(detail)],
            )
            .await
        }
    }
}
