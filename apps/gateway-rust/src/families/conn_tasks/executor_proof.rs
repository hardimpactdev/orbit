//! Public no-op proof admission and shared settlement for private proof fixtures.
use std::{net::SocketAddr, process::Stdio};

use crate::activity_http::{
    Answer, NodeRow, active_peer, error, gateway_db, gateway_response, has_gateway_authority,
    request_id, respond, target_access,
};
use crate::public_http::{CommandAudit, OriginalMultipartLength, PublicInput, has_request_body};
use laravel::axum::{
    Json,
    body::Bytes,
    extract::{ConnectInfo, Extension, Path},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use laravel::db::AnyTransaction;
use orbit_executor_core::action::Action;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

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

pub async fn diagnose(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    original: Option<Extension<OriginalMultipartLength>>,
    bytes: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    let response_id = request_id.clone();
    let task = laravel::task::spawn(async move {
        let has_body = has_request_body(&headers, original.map(|Extension(value)| value), &bytes);
        let input = match PublicInput::from_http(&headers, &uri, bytes) {
            Ok(input) => input,
            Err(answer) => {
                return Ok(CommandAudit::refuse_unparsed(
                    "node:executor:proof",
                    &request_id,
                    peer,
                    &Method::POST,
                    &uri,
                    answer,
                )
                .await);
            }
        };
        let audit = CommandAudit::start_for(
            "node:executor:proof",
            &request_id,
            peer,
            &Method::POST,
            &uri,
            &input.fields,
        )
        .await?;
        let mut target = None;
        let (status, body, _) = admit_public(
            peer,
            &node,
            has_body
                || input
                    .fields
                    .as_object()
                    .is_some_and(|fields| !fields.is_empty()),
            &request_id,
            &mut target,
        )
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "Executor proof admission failed");
            crate::activity_http::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        });
        if let Err(error) = audit.finish(target, status.as_u16(), &body).await {
            tracing::error!(%error, "Executor proof Activity completion failed");
        }
        Ok::<_, laravel::Error>(respond(status, &request_id, body))
    });
    match task.await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => gateway_response("node:executor:proof", &response_id, Err(error)),
        Err(error) => {
            tracing::error!(%error, "Executor proof request task failed");
            gateway_response(
                "node:executor:proof",
                &response_id,
                Err(laravel::abort_with(
                    500,
                    "executor proof request task failed",
                )),
            )
        }
    }
}

async fn admit_public(
    peer: SocketAddr,
    node: &str,
    has_input: bool,
    request_id: &str,
    target: &mut Option<i64>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(denied) => return Ok(denied),
    };
    let db = gateway_db()?;
    let Some(node) = db
        .query("select id, name from nodes where id = ?")
        .bind(node)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        ));
    };
    *target = Some(node.id);
    if let Some(denied) = target_access(&caller, node.id, &node.name).await? {
        return Ok(denied);
    }
    if !has_gateway_authority(caller.id).await? {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Gateway access is required.",
            json!({}),
        ));
    }
    if has_input {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"input": ["The executor diagnostic requires an empty body and no query parameters."]}),
        ));
    }

    Ok(
        crate::credential_admission::send(&crate::credential_admission::Request {
            request_id: request_id.to_owned(),
            caller: caller.id,
            replay: None,
            operation: crate::credential_admission::Operation::ExecutorProof { node: node.id },
        })
        .await
        .unwrap_or_else(|| {
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "executor.gateway_unavailable",
                "The private Gateway worker is unavailable.",
                json!({}),
            )
        }),
    )
}

pub(crate) async fn run_public_proof(node: i64, request_id: &str) -> laravel::Result<Answer> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    let now = crate::firewall::now();
    let operation = tx
        .query(
            r#"insert into operations
        (operation_version, child_versions, kind, target_type, target_id, node_id, input, state,
         status, sequence, attempts, triggered_by, request_id, created_at, updated_at)
        values (1, '[]', ?, 'node', ?, ?, '{"action":"proof.noop"}',
            '{"executor_proof_owner":"rust","executor_proof_public":true}',
            'queued', 1, 0, 'executor-proof', ?, ?, ?) returning id"#,
        )
        .bind(KIND)
        .bind(node)
        .bind(node)
        .bind(request_id)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "executor proof admission vanished"))?;
    super::firewall_notices::operation(&mut tx, operation, true, true).await?;
    tx.commit().await?;

    let mut transition = Transition {
        operation,
        request_id: request_id.to_owned(),
        wait: None,
    };
    mark_running(&transition).await?;
    transition.wait = observe_bound(&transition).await;
    settle(transition).await?;

    let mut tx = db.begin().await?;
    let mut data = crate::firewall::operation_data(&mut tx, operation, false).await?;
    data["steps"] = json!([]);
    tx.commit().await?;
    Ok((
        StatusCode::OK,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    ))
}

/// The private provider signs and waits for one already admitted proof. It can neither select a target nor admit one.
async fn observe_bound(transition: &Transition) -> Option<Wait> {
    let script = std::env::var_os("ORBIT_RUST_EXECUTOR_PROOF_PROVIDER")?;
    let php = std::env::var_os("ORBIT_RUST_EXECUTOR_PROOF_PHP")?;
    let input = serde_json::to_vec(&json!({
        "operation": transition.operation,
        "request_id": transition.request_id,
    }))
    .ok()?;
    let mut child = tokio::process::Command::new(php)
        .arg(script)
        .arg("executor-proof-observe")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(&input).await.ok()?;
    let output = child.wait_with_output().await.ok()?;
    if !output.status.success() {
        tracing::warn!(
            operation = transition.operation,
            "Executor proof provider did not return a receipt"
        );
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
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
    let _writer = crate::engine::WRITER.lock().await;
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
    let _writer = crate::engine::WRITER.lock().await;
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
            serde_json::from_str::<Value>(line),
            Ok(line) if line["operation"].as_str() == Some(id.to_string().as_str())
                && line["target"].as_str() == Some(target.to_string().as_str()) && line["action"] == Action::ProofNoop.name()
        )
    });
    (!matches).then_some("executor.proof_result_mismatch")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn public_proof_requires_gateway_authority_before_validating_input() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let uri = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(uri),
                );
            })
            .create();
        app.scope(async || {
            let db = gateway_db().unwrap();
            for statement in [
                "create table nodes (id integer primary key, name text, wireguard_ip text, status text)",
                "create table node_roles (node_id integer, role text, status text)",
                "create table node_access (consumer_node_id integer, serving_node_id integer)",
                "create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)",
                "insert into nodes values (1,'caller','127.0.0.1','active'),(2,'target','127.0.0.2','active'),(3,'inactive','127.0.0.3','inactive')",
                "insert into node_access values (1,2)",
            ] {
                db.query(statement).statement().await.unwrap();
            }
            let mut target = None;
            let (status, body, _) = admit_public("127.0.0.3:0".parse().unwrap(), "2", true, "", &mut target).await.unwrap();
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["error"]["code"], "peer.identity_unknown");
            assert_eq!(target, None);

            let peer = "127.0.0.1:0".parse().unwrap();
            let (status, body, _) = admit_public(peer, "2", true, "", &mut target).await.unwrap();
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["error"]["message"], "Gateway access is required.");
            assert_eq!(target, Some(2));

            db.query("insert into node_roles values (1,'gateway','active')").statement().await.unwrap();
            let (status, body, _) = admit_public(peer, "2", true, "", &mut target).await.unwrap();
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(body["error"]["details"]["input"][0], "The executor diagnostic requires an empty body and no query parameters.");
        }).await;
    }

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
                "operation": "61"})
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
            line_json: Some(json!({"status": "failed"}).to_string()),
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
