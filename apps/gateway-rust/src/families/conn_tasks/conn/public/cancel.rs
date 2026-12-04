//! Public cancellation admission. The existing engine and native workers own bound runs.
use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path, Request},
    http::{StatusCode, header::CONTENT_LENGTH},
    response::Response,
};
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::activity_http::{Answer, active_peer, error, gateway_db, request_id, respond};
use crate::families::conn_tasks::task_copy_completion::TaskCompletionAssistance;
use crate::families::instance::admission::{
    CancellationOutcome, CompleteCancellation, cancel_complete,
};
use crate::operation_show::{Requester, owning_access};
use crate::public_http::{
    CommandAudit, PublicInput, multipart, payload_too_large, unique_json, unsupported_content_type,
};

const COMMAND: &str = "operation:cancel";

/// RouteRustFamily forwards these kinds except for task-copy creates, which PHP settles with the group.
const OWNED_KINDS: &[&str] = &[
    "conn.pairing_create",
    "conn.pairing_revoke",
    "conn.gateway_sessions_revoke",
    "conn.environment_renew",
    "conn.session_hold",
    "instance.create",
    "instance.complete",
];

/// Instance recovery and task-group projection run under the same lock as the Operation end.
trait InstanceCancellation {
    fn settle_unstarted(
        &self,
        tx: &mut AnyTransaction<'_>,
        operation: i64,
    ) -> impl Future<Output = laravel::Result<Result<(), Answer>>> + Send;
}

struct SharedInstanceCancellation<'a> {
    request_id: &'a str,
}

impl InstanceCancellation for SharedInstanceCancellation<'_> {
    async fn settle_unstarted(
        &self,
        tx: &mut AnyTransaction<'_>,
        operation: i64,
    ) -> laravel::Result<Result<(), Answer>> {
        let kind = tx
            .query("select kind from operations where id = ?")
            .bind(operation)
            .scalar::<String>()
            .await?;
        if kind.as_deref() == Some("instance.complete") {
            let outcome = cancel_complete(
                tx,
                operation,
                CompleteCancellation::Request,
                &TaskCompletionAssistance {
                    request_id: Some(self.request_id.to_owned()),
                },
            )
            .await?;
            if outcome == CancellationOutcome::Settled {
                return Ok(Ok(()));
            }
            return Err(laravel::abort_with(
                500,
                "Instance cancellation disagrees with Conn pre-run classification",
            ));
        }
        let result = super::cancel_create::recover(tx, operation).await?;
        finish_unstarted(tx, operation, &crate::engine::now(), result.as_ref()).await?;
        tx.query("delete from route_publication_holds where operation_id = ?")
            .bind(operation)
            .statement()
            .await?;
        tx.query("delete from route_withdrawal_holds where operation_id = ?")
            .bind(operation)
            .statement()
            .await?;
        Ok(Ok(()))
    }
}

#[derive(laravel::db::FromRow)]
struct Operation {
    kind: String,
    target_type: String,
    target_id: i64,
    node_id: Option<i64>,
    operation_version: i64,
    parent_operation_id: Option<i64>,
    triggered_by: Option<String>,
    input: String,
    state: Option<String>,
    status: String,
    attempts: i64,
    started_at: Option<String>,
    cancel_requested_at: Option<String>,
    error_code: Option<String>,
    executor_result: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) enum Wake {
    Engine,
    Native,
    RoutePromotion,
}

async fn load_operation(
    tx: &mut AnyTransaction<'_>,
    id: i64,
) -> laravel::Result<Option<Operation>> {
    tx
        .query("select kind, target_type, target_id, node_id, operation_version, parent_operation_id,
            triggered_by, input, state, status, attempts, started_at, cancel_requested_at, error_code, executor_result
            from operations where id = ?")
        .bind(id).select_one_as::<Operation>().await
}

pub(super) async fn predecessor(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    request_id: &str,
) -> laravel::Result<Result<Option<Wake>, Answer>> {
    let Some(row) = load_operation(tx, id).await? else {
        return Ok(Ok(None));
    };
    transition(tx, id, &row, &SharedInstanceCancellation { request_id }).await
}

pub(super) async fn cancel(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(selector): Path<String>,
    request: Request,
) -> Response {
    let request_id = request_id(request.headers());
    let response_id = request_id.clone();
    laravel::task::spawn(async move {
        let headers = request.headers().clone();
        let uri = request.uri().clone();
        // Commit the running Activity before waiting for the body or starting admission.
        let Ok(mut audit) = CommandAudit::start(COMMAND, &request_id, peer, &uri, &json!({})).await
        else {
            let answer = unhandled();
            return respond(answer.0, &request_id, answer.1);
        };
        let mut subject = None;
        let mut wake = None;
        // RequireActiveWireGuardPeer and RequireNodeAccess answer before the body is read or parsed (#4583), so an
        // unknown peer or a Node without access never learns about a body error. For the callers that pass, multipart
        // is refused before the size limit, as the PHP relay does whatever its pool limit.
        let denied = authorized(peer, &selector, &mut subject)
            .await
            .unwrap_or_else(|_| Some(unhandled()));
        let answer = match denied {
            Some(answer) => answer,
            None => {
                if multipart(&headers) {
                    return audit
                        .refuse_input(&request_id, unsupported_content_type())
                        .await;
                }
                let content = match bounded_body(request).await {
                    Ok(content) => content,
                    Err(answer) => return audit.refuse_input(&request_id, answer).await,
                };
                let input = match PublicInput::from_http(&headers, &uri, content) {
                    Ok(input) => input,
                    Err(answer) => return audit.refuse_input(&request_id, answer).await,
                };
                audit.record_input(&input.fields);
                admit(
                    peer,
                    &selector,
                    &input.bytes,
                    &request_id,
                    &mut subject,
                    &mut wake,
                )
                .await
                .unwrap_or_else(|_| unhandled())
            }
        };
        if audit
            .finish_subject(
                subject.map(|(id, node)| ("App\\Models\\Operation", id, node)),
                answer.0.as_u16(),
                &answer.1,
            )
            .await
            .is_err()
        {
            tracing::error!(%request_id, "Conn cancellation Activity completion failed");
        }
        if let Some((id, kind)) = wake {
            drop(laravel::task::spawn(
                async move { publish_wake(id, kind).await },
            ));
        }
        respond(answer.0, &request_id, answer.1)
    })
    .await
    .unwrap_or_else(|_| {
        let answer = unhandled();
        respond(answer.0, &response_id, answer.1)
    })
}

/// The 2 MiB in-memory body limit, which the route lifts from the router so it applies after the access check.
const MAX_BODY: usize = 2 * 1024 * 1024;

/// The body, read up to MAX_BODY. A declared or streamed length past the limit is a 413.
async fn bounded_body(request: Request) -> Result<Bytes, Answer> {
    use futures_util::StreamExt as _;
    let declared = request
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok()?.parse::<u64>().ok());
    if declared.is_some_and(|length| length > MAX_BODY as u64) {
        return Err(payload_too_large());
    }
    let mut stream = request.into_body().into_data_stream();
    let mut content = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| {
            error(
                StatusCode::BAD_REQUEST,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        })?;
        if content.len() + chunk.len() > MAX_BODY {
            return Err(payload_too_large());
        }
        content.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(content))
}

/// The access answer before the body: None when the caller may cancel, else the answer to return. `admit` repeats the
/// check under the Operation lock.
async fn authorized(
    peer: SocketAddr,
    selector: &str,
    subject: &mut Option<(i64, Option<i64>)>,
) -> laravel::Result<Option<Answer>> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(Some(answer)),
    };
    let Some(id) = selector.parse::<i64>().ok().filter(|id| *id > 0) else {
        return Ok(Some(super::missing()));
    };
    let mut tx = gateway_db()?.begin().await?;
    let answer = guard(&mut tx, &caller, id, subject).await?.err();
    tx.rollback().await?;
    Ok(answer)
}

/// The Operation, then RequireNodeAccess with ServingNode::OperationOwning.
async fn guard(
    tx: &mut AnyTransaction<'_>,
    caller: &crate::activity_http::NodeRow,
    id: i64,
    subject: &mut Option<(i64, Option<i64>)>,
) -> laravel::Result<Result<Operation, Answer>> {
    let Some(row) = load_operation(tx, id).await? else {
        return Ok(Err(super::missing()));
    };
    if row.kind == "instance.create"
        && tx
            .query("select 1 from instances where id = ? and task_workspace_owner_id is not null")
            .bind(row.target_id)
            .scalar::<i64>()
            .await?
            .is_some()
    {
        return Ok(Err(super::missing()));
    }
    *subject = Some((id, row.node_id));
    if !OWNED_KINDS.contains(&row.kind.as_str()) {
        // PHP forwards only the kinds above; another kind here is a routing fault, never a cancel to answer.
        return Ok(Err(unhandled()));
    }
    let requester = Requester {
        kind: &row.kind,
        target_type: &row.target_type,
        target_id: row.target_id,
        triggered_by: row.triggered_by.as_deref(),
        input: &row.input,
        state: row.state.as_deref(),
    };
    if let Some(denied) = owning_access(caller, row.node_id, &requester, true).await? {
        return Ok(Err(denied));
    }
    Ok(Ok(row))
}

async fn admit(
    peer: SocketAddr,
    selector: &str,
    content: &[u8],
    request_id: &str,
    subject: &mut Option<(i64, Option<i64>)>,
    wake: &mut Option<(i64, Wake)>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    let Some(id) = selector.parse::<i64>().ok().filter(|id| *id > 0) else {
        return Ok(super::missing());
    };

    let mut tx = gateway_db()?.begin().await?;
    crate::engine::claim(&mut tx, id).await?;
    let row = match guard(&mut tx, &caller, id, subject).await? {
        Ok(row) => row,
        Err(answer) => return Ok(answer),
    };
    if !valid_body(content) {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"body": ["The request body must be an empty JSON object."]}),
        ));
    }
    let pending = match transition(
        &mut tx,
        id,
        &row,
        &SharedInstanceCancellation { request_id },
    )
    .await?
    {
        Ok(pending) => pending,
        Err(answer) => return Ok(answer),
    };
    let data = crate::firewall::operation_summary(&mut tx, id).await?;
    tx.commit().await?;
    *wake = pending.map(|kind| (id, kind));
    Ok((
        StatusCode::OK,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    ))
}

fn valid_body(content: &[u8]) -> bool {
    content
        .iter()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | 0 | 11))
        || unique_json(content).and_then(|value| value.as_object().map(serde_json::Map::is_empty))
            == Some(true)
}

async fn transition(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    row: &Operation,
    instances: &impl InstanceCancellation,
) -> laravel::Result<Result<Option<Wake>, Answer>> {
    let mut state: Value = row
        .state
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or(Value::Null);
    let run = state["swamp_run_id"].as_str();
    let engine = run == Some(format!("engine-{id}").as_str());
    let terminal = crate::engine::TERMINAL.contains(&row.status.as_str());
    let provider_done =
        state["engine"]["owner"] == "rust" && !state["engine"]["provider_terminal"].is_null();
    if !terminal
        && !provider_done
        && state["executor_order_issued"] == true
        && row.executor_result.is_none()
        && state["executor_order_absent"] != true
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "executor.already_started",
            "The signed power action has started and cannot be cancelled.",
            json!({}),
        )));
    }
    let unclaimed_completion = row.kind == "instance.complete"
        && row.operation_version == 1
        && row.parent_operation_id.is_none()
        && row.node_id.is_some_and(|node| {
            row.triggered_by.as_deref() == Some(format!("node:{node}").as_str())
        })
        && engine
        && row.started_at.is_none()
        && state["engine"]["owner"] == "rust"
        && state["engine"]["instance_plan"] == "instance.complete.r5"
        && state["engine"]["start_pending"] == true
        && state["engine"]["started_ms"].is_null();
    let never_ran = !terminal
        && !provider_done
        && (unclaimed_completion || (state["swamp_run_id"].is_null() && row.attempts == 0))
        && !(row.status == "running" && !state["swamp_start"].is_null());
    let now = crate::engine::now();
    if never_ran {
        if row.target_type == "instance" {
            if let Err(answer) = instances.settle_unstarted(tx, id).await? {
                return Ok(Err(answer));
            }
            tx.query("delete from rust_firewall_starts where operation_id=?")
                .bind(id)
                .statement()
                .await?;
            crate::firewall_notices::operation(tx, id, false, true).await?;
            return Ok(Ok(Some(Wake::RoutePromotion)));
        }
        finish_unstarted(tx, id, &now, None).await?;
        return Ok(Ok(None));
    }

    if !terminal && !provider_done && row.cancel_requested_at.is_none() {
        tx.query("update operations set cancel_requested_at = ?, sequence = sequence + 1, updated_at = ? where id = ?")
            .bind(&now).bind(&now).bind(id).statement().await?;
        crate::firewall_notices::operation(tx, id, false, true).await?;
    }
    if !terminal && engine {
        return Ok(Ok(Some(Wake::Engine)));
    }
    let outlives_timeout = row.status == "failed"
        && row.error_code.as_deref() == Some("operation.timed_out")
        && state["native_timeout"].is_object()
        && state["native_timeout"]["native_terminal_status"].is_null();
    if (!terminal || outlives_timeout)
        && run.is_some_and(|value| uuid::Uuid::parse_str(value).is_ok())
    {
        let fields = state
            .as_object_mut()
            .expect("a bound run has an object state");
        fields.remove("native_cancel_confirmed_at");
        fields.insert(
            "native_cancel_requested_at".into(),
            json!(laravel::time::Timestamp::now().to_string()),
        );
        tx.query(
            "update operations set state = ?, sequence = sequence + 1, updated_at = ? where id = ?",
        )
        .bind(state.to_string())
        .bind(&now)
        .bind(id)
        .statement()
        .await?;
        return Ok(Ok(Some(Wake::Native)));
    }
    Ok(Ok(None))
}

async fn finish_unstarted(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    now: &str,
    result: Option<&Value>,
) -> laravel::Result<()> {
    tx.query(
        "update operations set cancel_requested_at = coalesce(cancel_requested_at, ?),
        status = 'cancelled', finished_at = ?, error_code = null, current_step = null,
        failed_step = null, lock_key = null, result = coalesce(?, result), sequence = sequence + 1, updated_at = ? where id = ?",
    )
    .bind(now)
    .bind(now)
    .bind(result.map(Value::to_string))
    .bind(now)
    .bind(id)
    .statement()
    .await?;
    Ok(())
}

pub(super) async fn publish_wake(id: i64, kind: Wake) {
    if (crate::worker_rpc::BusRequest::Cancel {
        operation: id,
        native: matches!(kind, Wake::Native),
        promotion: matches!(kind, Wake::RoutePromotion),
    })
    .execute()
    .await
    .is_err()
    {
        tracing::warn!(operation = id, "Conn cancellation wake failed");
    }
}

fn unhandled() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SettleInstance;

    impl InstanceCancellation for SettleInstance {
        async fn settle_unstarted(
            &self,
            tx: &mut AnyTransaction<'_>,
            operation: i64,
        ) -> laravel::Result<Result<(), Answer>> {
            finish_unstarted(tx, operation, &crate::engine::now(), None).await?;
            tx.query("insert into instance_projection (operation_id) values (?)")
                .bind(operation)
                .statement()
                .await?;
            Ok(Ok(()))
        }
    }

    fn application(file: &tempfile::NamedTempFile) -> laravel::Application {
        let url = format!("sqlite://{}", file.path().display());
        laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .with_routing(|routing, _| super::super::register(routing))
            .create()
    }

    #[tokio::test]
    async fn direct_cancel_leaves_task_copy_creates_for_php() -> laravel::Result<()> {
        use laravel::testing::MakesHttpRequests;

        let file = tempfile::NamedTempFile::new()?;
        let app = application(&file);
        app.scope(async || {
            let db = gateway_db()?;
            for statement in [
                "create table nodes (id integer primary key, name text, wireguard_ip text, status text)",
                "insert into nodes values (1,'gateway','127.0.0.1','active')",
                "create table node_roles (node_id integer, role text, status text)",
                "insert into node_roles values (1,'gateway','active')",
                "create table activity_log (id integer primary key, log_name text, description text, event text,
                    properties text, request_id text, command text, caller_node_id integer, caller_ip text, status text,
                    created_at text, updated_at text, duration_ms integer, error_code text, subject_type text,
                    subject_id integer, target_node_id integer)",
                "create table instances (id integer primary key, task_workspace_owner_id integer)",
                "insert into instances values (9,17), (10,null)",
                "create table operations (id integer primary key, kind text, target_type text, target_id integer,
                    node_id integer, operation_version integer, parent_operation_id integer, triggered_by text,
                    input text, state text, status text, sequence integer, attempts integer, started_at text,
                    cancel_requested_at text, error_code text, executor_result text, result text, finished_at text,
                    current_step text, failed_step text, lock_key text, created_at text, updated_at text)",
                "insert into operations (id,kind,target_type,target_id,node_id,operation_version,input,status,sequence,attempts,lock_key)
                    values (7,'instance.create','instance',9,1,1,'{}','queued',1,0,'instance:9'),
                           (8,'instance.create','instance',10,1,1,'{}','queued',1,0,'instance:10')",
                "create table route_publication_holds (operation_id integer)",
                "insert into route_publication_holds values (7)",
                "create table route_withdrawal_holds (operation_id integer)",
                "create table rust_firewall_starts (operation_id integer)",
            ] {
                db.query(statement).statement().await?;
            }

            app.post("/api/v1/operations/7/cancel")
                .json(json!({}))
                .await
                .assert_not_found()
                .assert_exact_json(json!({"error": {
                    "code": "http.404", "message": "Resource not found.", "details": {}
                }}));
            assert_eq!(db.query("select count(*) from operations where id = 7 and status = 'queued'
                and sequence = 1 and cancel_requested_at is null and lock_key = 'instance:9'").scalar::<i64>().await?, Some(1));
            assert_eq!(db.query("select operation_id from route_publication_holds").scalar::<i64>().await?, Some(7));

            app.post("/api/v1/operations/8/cancel")
                .json(json!({}))
                .await
                .assert_ok()
                .assert_json_path("data.status", "cancelled");
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn access_denials_come_before_body_errors() -> laravel::Result<()> {
        use laravel::testing::MakesHttpRequests;

        let file = tempfile::NamedTempFile::new()?;
        let app = application(&file);
        app.scope(async || {
            let db = gateway_db()?;
            for statement in [
                "create table nodes (id integer primary key, name text, wireguard_ip text, status text)",
                "insert into nodes values (1,'caller','127.0.0.1','inactive'), (2,'gateway','10.6.0.1','active')",
                "create table node_roles (node_id integer, role text, status text)",
                "insert into node_roles values (2,'gateway','active')",
                "create table node_access (consumer_node_id integer, serving_node_id integer)",
                "create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)",
                "create table activity_log (id integer primary key, log_name text, description text, event text,
                    properties text, request_id text, command text, caller_node_id integer, caller_ip text, status text,
                    created_at text, updated_at text, duration_ms integer, error_code text, subject_type text,
                    subject_id integer, target_node_id integer)",
                "create table instances (id integer primary key, task_workspace_owner_id integer)",
                "insert into instances values (10,null)",
                "create table operations (id integer primary key, kind text, target_type text, target_id integer,
                    node_id integer, operation_version integer, parent_operation_id integer, triggered_by text,
                    input text, state text, status text, sequence integer, attempts integer, started_at text,
                    cancel_requested_at text, error_code text, executor_result text, result text, finished_at text,
                    current_step text, failed_step text, lock_key text, created_at text, updated_at text)",
                "insert into operations (id,kind,target_type,target_id,node_id,operation_version,input,status,sequence,attempts)
                    values (8,'instance.create','instance',10,2,1,'{}','queued',1,0)",
                "create table route_publication_holds (operation_id integer)",
                "create table route_withdrawal_holds (operation_id integer)",
                "create table rust_firewall_starts (operation_id integer)",
            ] {
                db.query(statement).statement().await?;
            }
            let malformed = async || {
                app.post("/api/v1/operations/8/cancel")
                    .header("content-type", "application/json")
                    .body("{")
                    .await
            };
            let multipart = async || {
                app.post("/api/v1/operations/8/cancel")
                    .header("content-type", "multipart/form-data; boundary=x")
                    .body("--x--\r\n")
                    .await
            };

            // An inactive peer gets its identity refusal, never the body error.
            for response in [malformed().await, multipart().await] {
                response
                    .assert_status(403)
                    .assert_json_path("error.code", "peer.identity_unknown");
            }

            // An active Node without access to the serving Node gets the access refusal.
            db.query("update nodes set status = 'active' where id = 1").statement().await?;
            for response in [malformed().await, multipart().await] {
                response
                    .assert_status(403)
                    .assert_json_path("error.code", "node_access.required")
                    .assert_json_path("error.details.serving_node.id", 2);
            }

            // With access, the body is read and refused.
            db.query("insert into node_access values (1,2)").statement().await?;
            malformed()
                .await
                .assert_status(422)
                .assert_json_path("error.code", "validation.failed")
                .assert_json_path("error.details.body.0", "The request body must be a valid JSON object.");
            multipart()
                .await
                .assert_status(422)
                .assert_json_path("error.details.body.0", "The request content type is unsupported.");
            app.post("/api/v1/operations/8/cancel")
                .json(json!({"reason": "x"}))
                .await
                .assert_status(422)
                .assert_json_path("error.details.body.0", "The request body must be an empty JSON object.");
            assert_eq!(db.query("select count(*) from operations where id = 8 and status = 'queued'
                and sequence = 1 and cancel_requested_at is null").scalar::<i64>().await?, Some(1));
            assert_eq!(db.query("select count(*) from activity_log where status = 'running'").scalar::<i64>().await?, Some(0));
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn access_denials_come_before_the_declared_body_limit() -> laravel::Result<()> {
        use laravel::testing::MakesHttpRequests;

        let file = tempfile::NamedTempFile::new()?;
        let app = application(&file);
        app.scope(async || {
            let db = gateway_db()?;
            for statement in [
                "create table nodes (id integer primary key, name text, wireguard_ip text, status text)",
                "insert into nodes values (1,'caller','127.0.0.1','inactive'), (2,'gateway','10.6.0.1','active')",
                "create table node_roles (node_id integer, role text, status text)",
                "insert into node_roles values (2,'gateway','active')",
                "create table node_access (consumer_node_id integer, serving_node_id integer)",
                "create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)",
                "create table activity_log (id integer primary key, log_name text, description text, event text,
                    properties text, request_id text, command text, caller_node_id integer, caller_ip text, status text,
                    created_at text, updated_at text, duration_ms integer, error_code text, subject_type text,
                    subject_id integer, target_node_id integer)",
                "create table instances (id integer primary key, task_workspace_owner_id integer)",
                "insert into instances values (10,null)",
                "create table operations (id integer primary key, kind text, target_type text, target_id integer,
                    node_id integer, operation_version integer, parent_operation_id integer, triggered_by text,
                    input text, state text, status text, sequence integer, attempts integer, started_at text,
                    cancel_requested_at text, error_code text, executor_result text, result text, finished_at text,
                    current_step text, failed_step text, lock_key text, created_at text, updated_at text)",
                "insert into operations (id,kind,target_type,target_id,node_id,operation_version,input,status,sequence,attempts)
                    values (8,'instance.create','instance',10,2,1,'{}','queued',1,0)",
                "create table route_publication_holds (operation_id integer)",
                "create table route_withdrawal_holds (operation_id integer)",
                "create table rust_firewall_starts (operation_id integer)",
            ] {
                db.query(statement).statement().await?;
            }
            let oversized = async || {
                app.post("/api/v1/operations/8/cancel")
                    .header("content-type", "application/json")
                    .header("content-length", (MAX_BODY + 1).to_string())
                    .body("{}")
                    .await
            };
            let failed = async |code: &str| {
                db.query("select count(*) from activity_log where command = 'operation:cancel' and status = 'failed'
                    and error_code = ?").bind(code).scalar::<i64>().await
            };

            oversized()
                .await
                .assert_status(403)
                .assert_json_path("error.code", "peer.identity_unknown");
            assert_eq!(failed("peer.identity_unknown").await?, Some(1));

            db.query("update nodes set status = 'active' where id = 1").statement().await?;
            oversized()
                .await
                .assert_status(403)
                .assert_json_path("error.code", "node_access.required");
            assert_eq!(failed("node_access.required").await?, Some(1));

            db.query("insert into node_access values (1,2)").statement().await?;
            oversized().await.assert_status(413);
            assert_eq!(failed("gateway.unhandled").await?, Some(1));

            // A body sent past the limit is refused as it is read.
            app.post("/api/v1/operations/8/cancel")
                .header("content-type", "application/json")
                .body(" ".repeat(MAX_BODY + 1))
                .await
                .assert_status(413);
            assert_eq!(failed("gateway.unhandled").await?, Some(2));
            assert_eq!(db.query("select count(*) from activity_log").scalar::<i64>().await?, Some(4));
            assert_eq!(db.query("select count(*) from operations where id = 8 and status = 'queued'
                and sequence = 1 and cancel_requested_at is null").scalar::<i64>().await?, Some(1));
            Ok(())
        }).await
    }

    /// PHP refuses multipart before its pool limit (RustFamilyRoutingTest "refuses a multipart Rust-owned cancel before
    /// any body limit"), so this listener refuses it before MAX_BODY.
    #[tokio::test]
    async fn multipart_is_refused_before_the_body_limit() -> laravel::Result<()> {
        use laravel::testing::MakesHttpRequests;

        let file = tempfile::NamedTempFile::new()?;
        let app = application(&file);
        app.scope(async || {
            let db = gateway_db()?;
            for statement in [
                "create table nodes (id integer primary key, name text, wireguard_ip text, status text)",
                "insert into nodes values (1,'caller','127.0.0.1','active'), (2,'gateway','10.6.0.1','active')",
                "create table node_roles (node_id integer, role text, status text)",
                "insert into node_roles values (2,'gateway','active')",
                "create table node_access (consumer_node_id integer, serving_node_id integer)",
                "insert into node_access values (1,2)",
                "create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)",
                "create table activity_log (id integer primary key, log_name text, description text, event text,
                    properties text, request_id text, command text, caller_node_id integer, caller_ip text, status text,
                    created_at text, updated_at text, duration_ms integer, error_code text, subject_type text,
                    subject_id integer, target_node_id integer)",
                "create table instances (id integer primary key, task_workspace_owner_id integer)",
                "insert into instances values (10,null)",
                "create table operations (id integer primary key, kind text, target_type text, target_id integer,
                    node_id integer, operation_version integer, parent_operation_id integer, triggered_by text,
                    input text, state text, status text, sequence integer, attempts integer, started_at text,
                    cancel_requested_at text, error_code text, executor_result text, result text, finished_at text,
                    current_step text, failed_step text, lock_key text, created_at text, updated_at text)",
                "insert into operations (id,kind,target_type,target_id,node_id,operation_version,input,status,sequence,attempts)
                    values (8,'instance.create','instance',10,2,1,'{}','queued',1,0)",
                "create table route_publication_holds (operation_id integer)",
                "create table route_withdrawal_holds (operation_id integer)",
                "create table rust_firewall_starts (operation_id integer)",
            ] {
                db.query(statement).statement().await?;
            }
            let over = 3 * 1024 * 1024;
            let multipart = "multipart/form-data; boundary=x";
            let cases = [
                ("multipart under 2 MiB", multipart, None, "--x--\r\n".to_owned(), 422, "validation.failed"),
                ("multipart over 2 MiB", multipart, None, "x".repeat(over), 422, "validation.failed"),
                ("declared multipart over 2 MiB", multipart, Some(over), "--x--\r\n".to_owned(), 422, "validation.failed"),
                ("JSON over 2 MiB", "application/json", None, format!(r#"{{"padding":"{}"}}"#, "x".repeat(over)), 413, "gateway.unhandled"),
            ];
            for (index, (case, content_type, declared, body, status, code)) in cases.into_iter().enumerate() {
                let mut request = app.post("/api/v1/operations/8/cancel").header("content-type", content_type);
                if let Some(length) = declared {
                    request = request.header("content-length", length.to_string());
                }
                request
                    .body(body)
                    .await
                    .assert_status(status)
                    .assert_json_path("error.code", code);
                assert_eq!(
                    db.query("select count(*) from activity_log where command = 'operation:cancel' and status = 'failed'
                        and error_code = ?").bind(code).scalar::<i64>().await?,
                    Some(if code == "validation.failed" { index as i64 + 1 } else { 1 }),
                    "{case}",
                );
            }
            assert_eq!(db.query("select count(*) from activity_log").scalar::<i64>().await?, Some(4));
            assert_eq!(db.query("select count(*) from operations where id = 8 and status = 'queued'
                and cancel_requested_at is null").scalar::<i64>().await?, Some(1));
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn cancellation_calls_instance_settlement_under_the_operation_lock() -> laravel::Result<()>
    {
        let file = tempfile::NamedTempFile::new()?;
        application(&file).scope(async || {
            let db = gateway_db()?;
            db.query("create table operations (id integer primary key, status text, cancel_requested_at text,
                finished_at text, error_code text, current_step text, failed_step text,
                lock_key text, result text, sequence integer, updated_at text)").statement().await?;
            db.query("create table rust_firewall_starts (operation_id integer)").statement().await?;
            db.query("create table instance_projection (operation_id integer)").statement().await?;
            db.query("insert into operations (id, status, sequence) values (7,'queued',1)").statement().await?;
            let row = Operation {
                kind: "instance.complete".into(), target_type: "instance".into(), target_id: 9,
                node_id: Some(23), operation_version: 1, parent_operation_id: None,
                triggered_by: Some("node:23".into()), input: "{}".into(), state: None,
                status: "queued".into(), attempts: 0, started_at: None, cancel_requested_at: None,
                error_code: None, executor_result: None,
            };
            let mut tx = db.begin().await?;
            crate::engine::claim(&mut tx, 7).await?;
            assert!(matches!(transition(&mut tx, 7, &row, &SettleInstance).await?, Ok(Some(Wake::RoutePromotion))));
            assert_eq!(tx.query("select status from operations where id = 7").scalar::<String>().await?.as_deref(), Some("cancelled"));
            assert_eq!(tx.query("select operation_id from instance_projection").scalar::<i64>().await?, Some(7));
            tx.rollback().await?;
            assert_eq!(db.query("select status from operations where id = 7").scalar::<String>().await?.as_deref(), Some("queued"));
            assert_eq!(db.query("select count(*) from instance_projection").scalar::<i64>().await?, Some(0));
            Ok(())
        }).await
    }
}
