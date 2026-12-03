//! Worker admission for `metrics.enable` (`POST /api/v1/metrics`).
use std::collections::BTreeMap;

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use super::{
    receipt_enable,
    role_input::{
        self, LOCK_KEY, MetricsAssignment, capture_role_input, catalog_config, dns_publishers,
        fence_available, gateway_paths, history_budget_seconds, hold_run, insert_receipt_steps,
        load_node, metrics_assignments, reject, snapshot_dns, unavailable,
    },
};
use crate::{
    activity_http::{Answer, gateway_db},
    credential_admission::Replay,
    engine,
    families::core_ops::metrics_credentials_worker::{ACTIVE_KEY, protected_setting},
    firewall_notices,
    public_http::{self, validation_error},
    route_publication::{certificates::PublicRoot, contributions::Contributions, dns},
    swamp_execution_copies::{self, Copy},
};

pub(crate) const KIND: &str = "metrics.enable";
const WORKFLOW: &str = "operation-metrics-enable";

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub deadline: crate::families::core_ops::publication_http::Deadline,
    pub node_id: i64,
    pub caddy: Vec<(i64, Contributions)>,
    pub dns: Option<Vec<dns::Hostname>>,
}

async fn password_for_convergence(
    tx: &mut AnyTransaction<'_>,
    node: i64,
) -> laravel::Result<String> {
    if let Some((_, existing)) = protected_setting(tx, node, ACTIVE_KEY).await?
        && !existing.is_empty()
    {
        return Ok(existing);
    }
    let mut bytes = [0_u8; 24];
    getrandom::fill(&mut bytes).map_err(engine::fail)?;
    use base64::Engine as _;
    let password = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let encrypted = laravel::crypt::encrypt_string(&password)?;
    tx.query(
        "insert into settings (scope_type,scope_id,key,value,is_secret,created_at,updated_at)
         values ('node',?,?,?,1,datetime('now'),datetime('now'))
         on conflict(scope_type,scope_id,key) do update set value = excluded.value, is_secret = 1, updated_at = excluded.updated_at",
    )
    .bind(node)
    .bind(ACTIVE_KEY)
    .bind(encrypted)
    .statement()
    .await?;
    Ok(password)
}

pub(crate) async fn commit(
    request_id: &str,
    caller: i64,
    replay: Option<Replay>,
    request: Request,
) -> laravel::Result<Answer> {
    let Request {
        deadline,
        node_id,
        caddy,
        dns: dns_contributions,
    } = request;
    let contribution_count = caddy.len();
    let contributions: BTreeMap<_, _> = caddy.into_iter().collect();
    if contributions.len() != contribution_count || caller <= 0 || node_id < 1 {
        return Ok(unavailable());
    }

    let (home, checkout, web) = gateway_paths();
    let root = PublicRoot::load(&home).await.ok();
    let probe = receipt_enable::probe(node_id).await;
    let config = catalog_config(&checkout, &web, &home);

    let db = gateway_db()?;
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
    if !existing.is_empty() {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "node.role_conflict",
            "The metrics role is already assigned; remove it before enabling it on another node.",
        ));
    }
    let Some(node) = load_node(&mut tx, node_id).await? else {
        return Ok(validation_error(
            "node_id",
            "The selected node id is invalid.",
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
    let assignment_id = tx
        .query(
            "insert into node_roles (node_id, role, status, cluster_id, created_at, updated_at)
             values (?, 'metrics', 'provisioning', null, ?, ?) returning id",
        )
        .bind(node.id)
        .bind(&at)
        .bind(&at)
        .insert_returning_id()
        .await?
        .ok_or_else(|| engine::fail("missing Metrics assignment ID"))?;
    let assignment = MetricsAssignment {
        id: assignment_id,
        node_id: node.id,
        status: "provisioning".into(),
    };

    let password = password_for_convergence(&mut tx, node.id).await?;
    let captured = match capture_role_input(
        &mut tx,
        &home,
        config,
        &assignment,
        &node,
        true,
        false,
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

    let plan = probe.as_ref().and_then(|p| {
        root.as_ref().and_then(|r| {
            receipt_enable::build_plan(
                p,
                &assignment,
                &node,
                &captured.intent,
                &captured.files,
                &password,
                r,
            )
        })
    });
    if plan.is_none()
        && laravel::resolve::<orbit_gateway::swamp_vault::VaultTransport>()
            .await
            .is_err()
    {
        return Ok(unavailable());
    }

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
        .ok_or_else(|| engine::fail("missing Metrics operation ID"))?;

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
        let steps = insert_receipt_steps(&mut tx, id, node.id, &plan.prepare).await?;
        let now_ms = engine::now_ms();
        let state = json!({
            "swamp_run_id": format!("engine-{id}"),
            "engine": {
                "owner": "rust",
                "start_pending": true,
                "admitted_ms": now_ms,
                "budget_seconds": budget,
                "deadline_ms": now_ms + budget * 1000,
                "metrics_enable_phase": "prepare",
                "receipt_plan": {
                    "kind": KIND,
                    "fence": LOCK_KEY,
                    "steps": Value::Object(steps),
                },
            },
            "metrics_publication": plan.publish,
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
        swamp_execution_copies::stage(
            &mut tx,
            id,
            WORKFLOW,
            &[Copy::new(
                format!("metrics-role-operation-{id}"),
                &password,
            )?],
        )
        .await?;
        false
    };

    let _ = &captured.certificates;
    let _ = role_input::LOCK_KEY;
    firewall_notices::operation(&mut tx, id, true, true).await?;
    let answer = public_http::operation_receipt(&mut tx, id, request_id).await?;
    deadline.commit(tx).await?;
    drop(writer);
    if receipt_owned && let Err(error) = engine::publish_start(id).await {
        tracing::warn!(operation = id, %error, "Metrics enable start remains pending");
    }
    Ok(answer)
}
