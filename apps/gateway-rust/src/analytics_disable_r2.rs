//! Record-only Analytics Disable. The public PHP Gateway owns authorization and projection.
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use laravel::axum::extract::Extension;
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::{IntoResponse, Response};
use laravel::db::AnyTransaction;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::activity_http::{gateway_db, request_id, respond};
use crate::firewall_ingress::PhpIngress;
use crate::firewall_notices;

const KIND: &str = "analytics.disable";
const VERSION_DEPRECATED: &str = "operation.version_deprecated";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scope {
    instance_id: i64,
    instance_node_id: i64,
    database: PathBuf,
    gateway: PathBuf,
}

#[derive(Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
enum Admission {
    Stock,
    Replay {
        id: i64,
    },
    Refuse {
        status: u16,
        error: Value,
    },
    Admit {
        node_id: i64,
        version: i64,
        input: Value,
        result: Value,
        state: Value,
        at: String,
    },
}

#[derive(laravel::db::FromRow)]
struct Binding {
    id: i64,
    value: String,
}

impl Scope {
    fn planner(&self) -> Option<PathBuf> {
        let database = PathBuf::from(std::env::var_os("DB_DATABASE")?)
            .canonicalize()
            .ok()?;
        let gateway = PathBuf::from(std::env::var_os("SPIKE_ANALYTICS_DISABLE_GATEWAY")?)
            .canonicalize()
            .ok()?;
        if self.database != database || self.gateway.canonicalize().ok()? != gateway {
            return None;
        }
        let planner = gateway.join("bin/analytics-disable-r2-plan.php");
        planner.is_file().then_some(planner)
    }
}

pub(crate) async fn admit(
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    laravel::axum::Json(scope): laravel::axum::Json<Scope>,
) -> Response {
    let request_id = request_id(&headers);
    let request = WorkerRequest {
        scope,
        request_id: request_id.clone(),
        key: headers
            .get("idempotency-key")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        fingerprint: ingress.fingerprint,
    };
    let relay = async {
        let reply = crate::worker_rpc::client(Duration::from_secs(12))?
            .post("http://127.0.0.1/engine/analytics-disable")
            .json(&request)
            .send()
            .await
            .map_err(crate::engine::fail)?;
        let status = reply.status();
        if status == StatusCode::NO_CONTENT {
            return Ok(status.into_response());
        }
        let body = reply.json().await.map_err(crate::engine::fail)?;
        Ok::<_, laravel::Error>(respond(status, &request_id, body))
    };
    relay.await.unwrap_or_else(|_| respond(StatusCode::SERVICE_UNAVAILABLE, &request_id,
        json!({"error":{"code":"analytics.gateway_unavailable","message":"The Gateway could not confirm Analytics Disable admission."}})))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerRequest {
    scope: Scope,
    request_id: String,
    key: Option<String>,
    fingerprint: Option<String>,
}

pub(crate) async fn worker(
    laravel::axum::Json(WorkerRequest {
        scope,
        request_id,
        key,
        fingerprint,
    }): laravel::axum::Json<WorkerRequest>,
) -> Response {
    let Some(planner) = scope.planner() else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let key = key.as_deref();
    let fingerprint = fingerprint.as_deref();
    match detach(&scope, planner, key, fingerprint, &request_id).await {
        Ok(Some((status, body))) => respond(status, &request_id, body),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(error) if error.to_string().contains(VERSION_DEPRECATED) => respond(
            StatusCode::CONFLICT,
            &request_id,
            json!({"error": {"code": VERSION_DEPRECATED,
                "message": "This Gateway cannot admit the selected Operation version."}}),
        ),
        Err(_) => {
            tracing::error!(%request_id, "Analytics Disable admission could not be confirmed");
            respond(
                StatusCode::SERVICE_UNAVAILABLE,
                &request_id,
                json!({"error": {"code": "analytics.gateway_unavailable",
                    "message": "The Gateway could not confirm Analytics Disable admission."}}),
            )
        }
    }
}

async fn detach(
    scope: &Scope,
    planner: PathBuf,
    key: Option<&str>,
    fingerprint: Option<&str>,
    request_id: &str,
) -> laravel::Result<Option<(StatusCode, Value)>> {
    let mut tx = gateway_db()?.begin().await?;
    // The neutral database API begins deferred. Take the writer without changing any row.
    tx.query("update operations set sequence = sequence where 0")
        .statement()
        .await?;
    let request = json!({
        "database": scope.database,
        "instance_id": scope.instance_id,
        "instance_node_id": scope.instance_node_id,
        "key": key,
        "fingerprint": fingerprint,
    });
    let outcome = tokio::time::timeout(Duration::from_secs(8), plan(planner, request))
        .await
        .map_err(|_| laravel::abort_with(503, "Analytics Disable planner timed out"))?
        .map_err(|_| laravel::abort_with(503, "Analytics Disable planner failed"))?;
    let id = match outcome {
        Admission::Stock => {
            tx.rollback().await?;
            return Ok(None);
        }
        Admission::Refuse { status, error } => {
            tx.rollback().await?;
            let status = StatusCode::from_u16(status).map_err(|_| laravel::abort(503))?;
            return Ok(Some((status, json!({"error": error}))));
        }
        Admission::Replay { id } => {
            tx.rollback().await?;
            id
        }
        Admission::Admit {
            node_id,
            version,
            input,
            result,
            state,
            at,
        } => {
            let setting = format!("analytics.site.{}", scope.instance_id);
            let binding = tx
                .query("select id, value from settings where scope_type = 'gateway' and scope_id = 0 and key = ? and value is not null")
                .bind(setting.as_str())
                .select_one_as::<Binding>()
                .await?
                .ok_or_else(|| laravel::abort(503))?;
            let id = tx
                .query("insert into operations
                    (kind, target_type, target_id, node_id, operation_version, child_versions,
                     input, state, status, sequence, attempts, triggered_by, worker,
                     request_id, idempotency_key, idempotency_fingerprint, created_at, updated_at)
                    values (?, 'instance', ?, ?, ?, '[]', ?, ?, 'queued', 1, 0, 'operator', 'rust', ?, ?, ?, ?, ?) returning id")
                .bind(KIND)
                .bind(scope.instance_id)
                .bind(node_id)
                .bind(version)
                .bind(input.to_string())
                .bind(state.to_string())
                .bind(request_id)
                .bind(key)
                .bind(fingerprint)
                .bind(at.as_str())
                .bind(at.as_str())
                .scalar::<i64>()
                .await?
                .ok_or_else(|| laravel::abort(503))?;

            firewall_notices::committed_operation(&mut tx, id, true, true).await?;
            let deleted = tx
                .query("delete from settings where id = ? and value = ?")
                .bind(binding.id)
                .bind(binding.value)
                .statement()
                .await?;
            if deleted.rows_affected() != 1
                || !detach_verified(&mut tx, scope.instance_id, &setting).await?
            {
                return Err(laravel::abort(503));
            }
            tx.query(
                "update operations set status = 'succeeded', sequence = 2, result = ?,
                       started_at = ?, finished_at = ?, updated_at = ? where id = ?",
            )
            .bind(result.to_string())
            .bind(at.as_str())
            .bind(at.as_str())
            .bind(at.as_str())
            .bind(id)
            .statement()
            .await?;
            firewall_notices::committed_operation(&mut tx, id, false, true).await?;
            tx.commit().await?;
            id
        }
    };
    Ok(Some((StatusCode::ACCEPTED, json!({"data": {"id": id}}))))
}

async fn plan(planner: PathBuf, request: Value) -> std::io::Result<Admission> {
    let mut child = Command::new("php")
        .arg(&planner)
        .current_dir(planner.parent().expect("planner directory").join(".."))
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("planner stdin"))?;
    stdin.write_all(request.to_string().as_bytes()).await?;
    drop(stdin);
    let output = child.wait_with_output().await?;
    if !output.status.success() {
        return Err(std::io::Error::other("planner exited unsuccessfully"));
    }
    serde_json::from_slice(&output.stdout).map_err(std::io::Error::other)
}

async fn detach_verified(
    tx: &mut AnyTransaction<'_>,
    instance_id: i64,
    setting: &str,
) -> laravel::Result<bool> {
    let exists = tx
        .query("select exists(select 1 from settings where scope_type = 'gateway' and scope_id = 0 and key = ?)
                      or exists(select 1 from routes r join route_analytics_trackings t on t.route_id = r.id
                                where r.kind = 'analytics_tracking' and t.instance_id = ?)")
        .bind(setting)
        .bind(instance_id)
        .scalar::<i64>()
        .await?;
    Ok(exists == Some(0))
}
