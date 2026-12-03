//! Worker admission for `metrics.disable` (`DELETE /api/v1/metrics`).
use std::collections::BTreeMap;

use laravel::axum::http::StatusCode;
use serde_json::{Value, json};

use super::{
    receipt_disable,
    role_input::{
        LOCK_KEY, capture_current_runtime_files, capture_role_input, catalog_config,
        dns_publishers, fence_available, gateway_paths, history_budget_seconds, hold_run,
        insert_receipt_steps, load_node, metrics_assignments, reject, snapshot_dns, unavailable,
    },
};
use crate::{
    activity_http::{Answer, gateway_db},
    credential_admission::Replay,
    engine,
    families::core_ops::metrics_credentials_worker::{ACTIVE_KEY, protected_setting},
    firewall_notices, public_http,
    route_publication::{certificates::PublicRoot, contributions::Contributions, dns},
};

pub(crate) const KIND: &str = "metrics.disable";
const WORKFLOW: &str = "operation-metrics-disable";

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub force: bool,
    pub purge_data: bool,
    pub caddy: Vec<(i64, Contributions)>,
    pub dns: Option<Vec<dns::Hostname>>,
}

pub(crate) async fn commit(
    request_id: &str,
    caller: i64,
    replay: Option<Replay>,
    request: Request,
) -> laravel::Result<Answer> {
    let Request {
        force,
        purge_data,
        caddy,
        dns: dns_contributions,
    } = request;
    let contribution_count = caddy.len();
    let contributions: BTreeMap<_, _> = caddy.into_iter().collect();
    if contributions.len() != contribution_count || caller <= 0 {
        return Ok(unavailable());
    }

    let (home, checkout, web) = gateway_paths();
    let root = PublicRoot::load(&home).await.ok();
    let config = catalog_config(&checkout, &web, &home);
    let db = gateway_db()?;

    // Pre-writer probe for receipt-plan qualification (no writer lock held during NATS reads).
    let probe = if force && !purge_data {
        let mut rtx = db.begin().await?;
        let existing = metrics_assignments(&mut rtx).await?;
        let candidate = match existing.as_slice() {
            [assignment] if assignment.status == "active" => {
                protected_setting(&mut rtx, assignment.node_id, ACTIVE_KEY)
                    .await?
                    .map(|(_, pw)| (assignment.node_id, assignment.id, pw))
            }
            _ => None,
        };
        rtx.rollback().await?;
        match candidate {
            Some((node_id, assignment_id, pw)) => {
                receipt_disable::probe(node_id, assignment_id, &pw).await
            }
            None => None,
        }
    } else {
        None
    };

    let writer = engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    tx.query("update operations set sequence = sequence where 0")
        .statement()
        .await?;

    if let Some(identity) = &replay
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request_id).await?
    {
        return Ok(answer);
    }
    if !fence_available(&mut tx).await? {
        return Ok(reject(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Metrics Operation holds the role or its credential.",
        ));
    }
    let existing = metrics_assignments(&mut tx).await?;
    let [assignment] = existing.as_slice() else {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "node.role_conflict",
            "Metrics removal requires one assignment.",
        ));
    };
    let Some(node) = load_node(&mut tx, assignment.node_id).await? else {
        return Ok(reject(
            StatusCode::CONFLICT,
            "metrics.node_ineligible",
            "Metrics requires an active managed SSH Node.",
        ));
    };
    if node.platform != "linux" {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "metrics.platform_unsupported",
            "Metrics requires Linux.",
        ));
    }
    if !node.managed_eligible() {
        return Ok(reject(
            StatusCode::CONFLICT,
            "metrics.node_ineligible",
            "Metrics requires an active managed SSH Node.",
        ));
    }
    if !force {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "metrics.force_required",
            "Metrics removal requires force.",
        ));
    }

    let was_active = assignment.status == "active";
    let publishers = dns_publishers(&mut tx).await?;
    if !publishers.is_empty() && dns_contributions.is_none() {
        return Ok(reject(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Metrics Operation holds the role or its credential.",
        ));
    }
    let dns_entries = dns_contributions.as_deref().unwrap_or_default();
    let mut before_dns = BTreeMap::new();
    if !publishers.is_empty() {
        let snapshot = snapshot_dns(&mut tx, dns_entries).await?;
        for &dns_node_id in &publishers {
            before_dns.insert(dns_node_id, snapshot.clone());
        }
    }

    let at = engine::now();
    tx.query(
        "update node_roles set status = 'removing', failed_step = null, error_code = null, updated_at = ? where id = ?",
    )
    .bind(&at)
    .bind(assignment.id)
    .statement()
    .await?;

    let mut removing_assignment = assignment.clone();
    removing_assignment.status = "removing".into();
    let captured = match capture_role_input(
        &mut tx,
        &home,
        config,
        &removing_assignment,
        &node,
        false,
        purge_data,
        &before_dns,
        &contributions,
        dns_entries,
        root.as_ref(),
    )
    .await?
    {
        Ok(captured) => captured,
        Err(answer) => return Ok(answer),
    };

    let plan = if was_active && !purge_data {
        if let Some(probe) = &probe {
            let password = protected_setting(&mut tx, node.id, ACTIVE_KEY)
                .await?
                .map(|(_, pw)| pw);
            if let Some(password) = password {
                match capture_current_runtime_files(&mut tx, &node, root.as_ref()).await? {
                    Ok(current_files) => receipt_disable::build_plan(
                        probe,
                        &removing_assignment,
                        &node,
                        &captured.intent,
                        &current_files,
                        &password,
                    ),
                    Err(_) => None,
                }
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let id = tx
        .query(
            "insert into operations
             (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
              triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
             values (1,?,'metrics',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id",
        )
        .bind(KIND)
        .bind(node.id)
        .bind(node.id)
        .bind(captured.intent.to_string())
        .bind(request_id)
        .bind(replay.as_ref().map(|r| r.key.as_str()))
        .bind(replay.as_ref().map(|r| r.fingerprint.as_str()))
        .bind(LOCK_KEY)
        .bind(&at)
        .bind(&at)
        .insert_returning_id()
        .await?
        .ok_or_else(|| engine::fail("missing Metrics disable operation ID"))?;

    if !hold_run(&mut tx, id, &captured.publication_nodes, &at).await? {
        tx.rollback().await?;
        return Ok(reject(
            StatusCode::CONFLICT,
            "route.publication_held",
            "A Route write holds a Node that serves Metrics. Retry when it ends.",
        ));
    }

    let receipt_owned = if let Some(plan) = plan {
        let budget = history_budget_seconds(&mut tx, KIND).await?;
        let steps = insert_receipt_steps(&mut tx, id, node.id, &plan).await?;
        let now_ms = engine::now_ms();
        let state = json!({
            "swamp_run_id": format!("engine-{id}"),
            "engine": {
                "owner": "rust",
                "start_pending": true,
                "admitted_ms": now_ms,
                "budget_seconds": budget,
                "deadline_ms": now_ms + budget * 1000,
                "receipt_plan": {
                    "kind": KIND,
                    "fence": LOCK_KEY,
                    "steps": Value::Object(steps),
                },
            },
        });
        tx.query(
            "update operations set state = ?, sequence = sequence + 1, updated_at = ? where id = ?",
        )
        .bind(state.to_string())
        .bind(&at)
        .bind(id)
        .statement()
        .await?;
        true
    } else {
        public_http::stage_native_start(
            &mut tx,
            id,
            &json!({"swamp_start": {"key": format!("operation:{id}"), "workflow": WORKFLOW}}),
        )
        .await?;
        false
    };

    firewall_notices::operation(&mut tx, id, true, true).await?;
    let answer = public_http::operation_receipt(&mut tx, id, request_id).await?;
    tx.commit().await?;
    drop(writer);
    if receipt_owned && let Err(error) = engine::publish_start(id).await {
        tracing::warn!(operation = id, %error, "Metrics disable start remains pending");
    }
    Ok(answer)
}
