//! Public cancellation admission. The existing engine and native workers own bound runs.
use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use laravel::db::AnyTransaction;
use orbit_nats::subjects;
use serde_json::{Value, json};

use crate::activity_http::{Answer, active_peer, error, gateway_db, request_id, respond};
use crate::families::conn_tasks::task_copy_completion::TaskCompletionAssistance;
use crate::families::instance::admission::{
    CancellationOutcome, CompleteCancellation, cancel_complete,
};
use crate::public_http::{CommandAudit, PublicInput, unique_json};

const COMMAND: &str = "conn:operation:cancel";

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
    uri: Uri,
    headers: HeaderMap,
    content: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    let response_id = request_id.clone();
    laravel::task::spawn(async move {
        let input = PublicInput::from_http(&headers, &uri, content.clone());
        let mut subject = None;
        let mut wake = None;
        let answer = match CommandAudit::start(COMMAND, &request_id, peer, &uri, &input.fields)
            .await
        {
            Ok(audit) => {
                let answer = admit(
                    peer,
                    &selector,
                    &content,
                    &request_id,
                    &mut subject,
                    &mut wake,
                )
                .await
                .unwrap_or_else(|_| unhandled());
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
                answer
            }
            Err(_) => unhandled(),
        };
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
    let Some(row) = load_operation(&mut tx, id).await? else {
        return Ok(super::missing());
    };
    *subject = Some((id, row.node_id));
    if !super::enabled().await? {
        return Ok(error(
            StatusCode::CONFLICT,
            "extension.disabled",
            "The conn extension is disabled.",
            json!({}),
        ));
    }
    if !super::collection_access(caller.id, super::active_gateway().await?).await? {
        return Ok(super::denied(&caller, None));
    }
    if !valid_body(content) {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"body": ["The request body must be an empty JSON object."]}),
        ));
    }
    if !owns(&mut tx, &row, caller.id).await? {
        return Ok(super::missing());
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
    let mut data = crate::firewall::operation_data(&mut tx, id, true).await?;
    if data["input"]
        .as_object()
        .is_some_and(serde_json::Map::is_empty)
    {
        data["input"] = json!([]);
    }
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

async fn owns(tx: &mut AnyTransaction<'_>, row: &Operation, caller: i64) -> laravel::Result<bool> {
    let expected = match row.kind.as_str() {
        "conn.pairing_create" | "conn.session_hold" => "conn_pairing",
        "conn.pairing_revoke" => "conn_pairing_node",
        "conn.gateway_sessions_revoke" | "conn.environment_renew" => "conn_environment",
        "instance.create" | "instance.complete" => "instance",
        _ => return Ok(false),
    };
    if row.target_type != expected {
        return Ok(false);
    }
    if expected != "instance" {
        let input: Value = serde_json::from_str(&row.input)?;
        return Ok(input["caller_node_id"].as_i64() == Some(caller));
    }
    let node = format!("node:{caller}");
    if row.triggered_by.as_deref() == Some(&node) {
        return Ok(true);
    }
    Ok(row.kind == "instance.complete"
        && tx.query("select id from operations where kind = 'instance.create' and target_type = 'instance'
            and target_id = ? and triggered_by = ? limit 1")
            .bind(row.target_id).bind(node).scalar::<i64>().await?.is_some())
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
    let subject = match kind {
        Wake::Engine => subjects::ENGINE_DEADLINE,
        Wake::Native | Wake::RoutePromotion => subjects::ENGINE_START,
    };
    let headers = crate::engine::headers(&[(
        "Nats-Msg-Id",
        format!("conn-cancel-{}-{id}", uuid::Uuid::new_v4()),
    )]);
    let event = json!({"operation": id,
        "conn_native_cancel": matches!(kind, Wake::Native),
        "conn_cancel_promote_routes": matches!(kind, Wake::RoutePromotion)
    });
    if crate::engine::publish(subject.into(), headers, event.to_string().into_bytes())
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

    #[tokio::test]
    async fn cancellation_calls_instance_settlement_under_the_operation_lock() -> laravel::Result<()>
    {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application.scope(async || {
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
            assert!(owns(&mut tx, &row, 23).await?);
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
