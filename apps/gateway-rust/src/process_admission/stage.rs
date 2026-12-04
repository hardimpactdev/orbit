//! Shared Process admission fences, unit rendering, and Operation staging.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    activity_http::{Answer, error},
    engine,
    firewall_notices::committed_operation,
    public_http,
};

#[derive(Deserialize)]
pub(crate) struct OrderedStep {
    pub(crate) name: String,
    pub(crate) spec: Value,
}

#[derive(Deserialize)]
pub(crate) struct UnitTemplate {
    pub(crate) before_id: String,
    pub(crate) between: String,
    pub(crate) after_env: Option<String>,
    pub(crate) managed_env_body: Option<String>,
}

/// Keep the final write and its worker acknowledgement within the PHP relay budget.
pub(crate) async fn commit(
    mut tx: AnyTransaction<'_>,
    op: i64,
    request: &str,
    deadline: tokio::time::Instant,
    publish_engine: bool,
) -> laravel::Result<Answer> {
    let answer = public_http::accepted_operation(&mut tx, op, false, request).await?;
    if tokio::time::Instant::now() >= deadline {
        return Ok(super::target_unavailable());
    }
    tx.commit().await?;
    if publish_engine {
        let _ = tokio::time::timeout_at(deadline, crate::engine_worker::request_start(op)).await;
    }
    Ok(answer)
}

/// Mirror `ProcessOperationAdmission::assertNotUpgrading`.
pub(crate) async fn assert_not_upgrading(
    tx: &mut AnyTransaction<'_>,
    process_id: i64,
    process_name: &str,
) -> laravel::Result<Result<(), Answer>> {
    let upgrading: Option<i64> = tx
        .query(
            "select id from operations
             where kind='process.upgrade' and target_type='process' and target_id=?
               and status in ('queued','running','waiting')
             limit 1",
        )
        .bind(process_id)
        .scalar()
        .await?;
    if upgrading.is_some() {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            &format!("An upgrade holds Process [{process_name}]."),
            json!({}),
        )));
    }
    Ok(Ok(()))
}

/// Mirror `EngineTargetFence::free('process:' . $id)`.
pub(crate) async fn assert_fence_free(
    tx: &mut AnyTransaction<'_>,
    process_id: i64,
) -> laravel::Result<Result<(), Answer>> {
    let fence = format!("process:{process_id}");
    let held: Option<i64> = tx
        .query(
            "select id from operations
             where lock_key=? and status in ('queued','running','waiting')
             limit 1",
        )
        .bind(&fence)
        .scalar()
        .await?;
    if held.is_some() {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Operation owns this target.",
            json!({}),
        )));
    }
    Ok(Ok(()))
}

/// Mirror `EngineTargetFence::alone` + `parentRemoving` for a Process Operation.
pub(crate) async fn assert_alone(
    tx: &mut AnyTransaction<'_>,
    operation_id: i64,
    process_id: i64,
    owner_type: &str,
    owner_id: i64,
) -> laravel::Result<Result<(), Answer>> {
    let other: Option<i64> = tx
        .query(
            "select id from operations
             where target_type='process' and target_id=? and id!=?
               and status in ('queued','running','waiting')
             limit 1",
        )
        .bind(process_id)
        .bind(operation_id)
        .scalar()
        .await?;
    if other.is_some() {
        return Ok(Err(busy_acts()));
    }
    let parent_removing: Option<i64> = if owner_type == "instance"
        || owner_type == r"App\Models\Instance"
    {
        tx.query(
            "select id from operations
             where kind='instance.destroy' and target_type='instance' and target_id=?
               and status in ('queued','running','waiting')
             limit 1",
        )
        .bind(owner_id)
        .scalar()
        .await?
    } else {
        tx.query(
            "select id from operations
             where status in ('queued','running','waiting')
               and ((kind in ('node.remove','node.role_remove') and target_type='node' and target_id=?)
                 or (kind='database_server.destroy' and json_extract(input,'$.process_id')=?))
             limit 1",
        )
        .bind(owner_id)
        .bind(process_id)
        .scalar()
        .await?
    };
    if parent_removing.is_some() {
        return Ok(Err(busy_acts()));
    }
    Ok(Ok(()))
}

fn busy_acts() -> Answer {
    error(
        StatusCode::CONFLICT,
        "operation.target_busy",
        "Another Operation acts on this target.",
        json!({}),
    )
}

/// Render a systemd unit and its SHA-256 hash using the real persisted Process ID.
pub(crate) fn render_unit_for_id(template: &UnitTemplate, process_id: i64) -> (String, String) {
    let id_marker = format!("X-Orbit-Process-ID={process_id}");
    let rendered = match (&template.managed_env_body, &template.after_env) {
        (Some(body), Some(after_env)) => {
            let env_content = format!("# Orbit Process {process_id}\n{body}");
            let env_hash = hex::encode(Sha256::digest(env_content.as_bytes()));
            let env_line =
                format!("EnvironmentFile=/etc/orbit/processes/{process_id}/{env_hash}.env");
            format!(
                "{}{id_marker}{}{env_line}{after_env}",
                template.before_id, template.between
            )
        }
        _ => format!("{}{id_marker}{}", template.before_id, template.between),
    };
    let hash = hex::encode(Sha256::digest(rendered.as_bytes()));
    (rendered, hash)
}

/// Mirror `RustProcessLifecycle::install('process.create', $unit, $id, $unitBytes)`.
pub(crate) fn install_steps_for_create(
    unit: &str,
    process_id: i64,
    unit_bytes: &str,
) -> laravel::Result<Vec<OrderedStep>> {
    const BUDGET_MS: i64 = 20_000;
    let path = format!("/etc/systemd/system/{unit}");
    let marker = format!("/run/orbit-process-reload-{process_id}");
    let encoded = STANDARD.encode(unit_bytes.as_bytes());
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| laravel::abort_with(500, "process.nonce_failed"))?;
    let policy = json!({
        "unit": unit,
        "enabled": false,
        "state": "stopped",
        "budget_ms": BUDGET_MS,
        "strict": true,
    });
    let mut final_stop = policy.clone();
    final_stop["final_stop"] = json!(true);

    Ok(vec![
        OrderedStep {
            name: "publish-unit".to_owned(),
            spec: json!({
                "action": "file.ensure",
                "input": {
                    "path": path,
                    "state": "file",
                    "content": {"blob": {"base64": encoded}},
                    "owner": {"user": "root", "group": "root", "mode": "0644"},
                    "expect_absent": true,
                },
            }),
        },
        OrderedStep {
            name: "load-unit-file".to_owned(),
            spec: json!({
                "action": "systemd.manager.ensure",
                "input": {
                    "reloaded": true,
                    "budget_ms": BUDGET_MS,
                    "files": {
                        "nonce": hex::encode(nonce),
                        "marker": marker,
                        "units": [unit],
                    },
                },
                "when": {"step": "publish-unit", "changed": true},
            }),
        },
        OrderedStep {
            name: "apply-unit".to_owned(),
            spec: json!({
                "action": "systemd.unit.ensure",
                "input": policy,
            }),
        },
        OrderedStep {
            name: "activate-unit-file".to_owned(),
            spec: json!({
                "action": "systemd.manager.ensure",
                "input": {
                    "reloaded": true,
                    "force": true,
                    "budget_ms": BUDGET_MS,
                },
            }),
        },
        OrderedStep {
            name: "final-stop".to_owned(),
            spec: json!({
                "action": "systemd.unit.ensure",
                "input": final_stop,
            }),
        },
        OrderedStep {
            name: "verify-unit".to_owned(),
            spec: json!({
                "action": "systemd.unit.read",
                "input": {"unit": unit, "budget_ms": BUDGET_MS},
                "expect": {
                    "load_state": "loaded",
                    "active_state": "inactive",
                    "unit_file_state": "disabled",
                },
            }),
        },
        OrderedStep {
            name: "clear-reload-marker".to_owned(),
            spec: json!({
                "action": "file.ensure",
                "input": {"path": marker, "state": "absent"},
            }),
        },
    ])
}

/// Insert a Swamp-backed Process Operation and stage its native start.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stage_swamp(
    tx: &mut AnyTransaction<'_>,
    kind: &str,
    process_id: i64,
    node_id: i64,
    input: &Value,
    workflow: &str,
    request: &str,
    key: Option<(&str, &str)>,
) -> laravel::Result<i64> {
    stage_swamp_with_lock(
        tx, kind, process_id, node_id, None, input, workflow, request, key,
    )
    .await
}

/// Insert a Swamp-backed Process Operation with an optional lock key and stage its native start.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stage_swamp_with_lock(
    tx: &mut AnyTransaction<'_>,
    kind: &str,
    process_id: i64,
    node_id: i64,
    lock_key: Option<&str>,
    input: &Value,
    workflow: &str,
    request: &str,
    key: Option<(&str, &str)>,
) -> laravel::Result<i64> {
    let op = tx
        .query(
            "insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,
                input,state,child_versions,status,sequence,attempts,triggered_by,request_id,
                idempotency_key,idempotency_fingerprint,created_at,updated_at)
             values (1,?,'process',?,?,?,?,'[]','[]','queued',1,0,'operator',?,?,?,datetime('now'),datetime('now')) returning id",
        )
        .bind(kind)
        .bind(process_id)
        .bind(node_id)
        .bind(lock_key)
        .bind(input.to_string())
        .bind(request)
        .bind(key.map(|(k, _)| k))
        .bind(key.map(|(_, f)| f))
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "process.operation_missing"))?;
    committed_operation(tx, op, true, true).await?;
    let state = json!({"swamp_start": {"key": format!("operation:{op}"), "workflow": workflow}});
    public_http::stage_native_start(tx, op, &state).await?;
    Ok(op)
}

/// Insert a receipt-plan Process Operation under its Process fence and bind its steps.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stage_receipt_plan(
    tx: &mut AnyTransaction<'_>,
    kind: &str,
    process_id: i64,
    owner_type: &str,
    owner_id: i64,
    node_id: i64,
    input: &Value,
    steps: Vec<OrderedStep>,
    budget_seconds: i64,
    request: &str,
    key: Option<(&str, &str)>,
) -> laravel::Result<Result<i64, Answer>> {
    let fence = format!("process:{process_id}");
    let op = tx
        .query(
            "insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,
                input,state,child_versions,status,sequence,attempts,triggered_by,request_id,
                idempotency_key,idempotency_fingerprint,created_at,updated_at)
             values (1,?,'process',?,?,?,?,'[]','[]','queued',1,0,'operator',?,?,?,datetime('now'),datetime('now')) returning id",
        )
        .bind(kind)
        .bind(process_id)
        .bind(node_id)
        .bind(&fence)
        .bind(input.to_string())
        .bind(request)
        .bind(key.map(|(k, _)| k))
        .bind(key.map(|(_, f)| f))
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "process.operation_missing"))?;

    if let Err(answer) = assert_alone(tx, op, process_id, owner_type, owner_id).await? {
        return Ok(Err(answer));
    }

    let now = engine::now_ms();
    let deadline = budget_seconds
        .checked_mul(1000)
        .and_then(|duration| now.checked_add(duration))
        .filter(|deadline| *deadline > now)
        .ok_or_else(|| laravel::abort_with(500, "process.budget_invalid"))?;

    let mut previous = json!([]);
    let mut specs = Map::new();
    for OrderedStep { name, mut spec } in steps {
        let step_node = spec["node"].as_i64().unwrap_or(node_id);
        let action = spec["action"]
            .as_str()
            .ok_or_else(|| laravel::abort_with(500, "process.step_invalid"))?;
        let target = spec["target"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| step_node.to_string());
        let after = spec.get("after").cloned().unwrap_or(previous);
        let budget_ms = spec["budget_ms"].as_i64().unwrap_or(180_000);
        let resend_ms = spec["resend_ms"].as_i64().unwrap_or(10_000);
        let optional = i64::from(spec["optional"].as_bool().unwrap_or(false));
        let success = if spec.get("expect").is_some() || spec.get("receipt_expect").is_some() {
            "output"
        } else {
            "applied"
        };
        tx.query(
            "insert into operation_engine_steps (operation_id,name,node_id,action,target,\"after\",
                status,sends,budget_ms,resend_ms,optional,success,created_at,updated_at)
             values (?,?,?,?,?,?,'pending',0,?,?,?,?,datetime('now'),datetime('now'))",
        )
        .bind(op)
        .bind(&name)
        .bind(step_node)
        .bind(action)
        .bind(&target)
        .bind(after.to_string())
        .bind(budget_ms)
        .bind(resend_ms)
        .bind(optional)
        .bind(success)
        .statement()
        .await?;
        spec["node"] = json!(step_node);
        specs.insert(name.clone(), spec);
        previous = json!([name]);
    }
    let state = json!({
        "swamp_run_id": format!("engine-{op}"),
        "engine": {
            "owner": "rust",
            "start_pending": true,
            "admitted_ms": now,
            "budget_seconds": budget_seconds,
            "deadline_ms": deadline,
            "receipt_plan": {
                "kind": kind,
                "fence": fence,
                "steps": specs,
            },
        },
    });
    tx.query("update operations set state=? where id=?")
        .bind(state.to_string())
        .bind(op)
        .statement()
        .await?;
    committed_operation(tx, op, true, true).await?;
    Ok(Ok(op))
}
